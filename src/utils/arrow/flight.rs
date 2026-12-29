/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

use crate::event::Event;
use crate::handlers::http::base_path;
use crate::handlers::http::cluster::utils::node_url;
use crate::handlers::http::ingest::push_logs_unchecked;
use crate::handlers::http::query::Query as QueryJson;
use crate::parseable::PARSEABLE;
use crate::query::referenced_columns::referenced_columns;
use crate::query::staged_rows::StagedCoverage;
use crate::query::stream_schema_provider::{extract_primary_filter, is_within_staging_window};
use crate::storage::PARSEABLE_ROOT_DIRECTORY;
use crate::utils::time::TimeRange;
use crate::{
    handlers::http::modal::{IngestorMetadata, NodeMetadata, NodeType},
    option::Mode,
};

use std::error::Error;
use std::sync::Arc;

use arrow_array::{ArrayRef, RecordBatch, RecordBatchOptions, make_array};
use arrow_flight::decode::FlightRecordBatchStream;
use arrow_flight::encode::FlightDataEncoderBuilder;
use arrow_flight::{FlightData, FlightDescriptor, Ticket};
use arrow_ipc::writer::IpcWriteOptions;
use arrow_schema::{ArrowError, DataType, FieldRef, Schema, SchemaRef};
use arrow_select::concat::concat_batches;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use datafusion::common::Spans;
use datafusion::logical_expr::{BinaryExpr, LogicalPlan};
use datafusion::prelude::Expr;
use datafusion::scalar::ScalarValue;
use futures::{Stream, StreamExt, TryStreamExt, stream};
use serde::Deserialize;
use serde_json::error::Category;

use tonic::{Code, Request, Response, Status};

use arrow_flight::FlightClient;
use http::uri::Scheme;
use rustls::ClientConfig;
use tonic::transport::{Channel, Uri};
use url::{Url, form_urlencoded::byte_serialize};

use super::flight_tls;

pub type DoGetStream = stream::BoxStream<'static, Result<FlightData, Status>>;

pub fn get_query_from_ticket(req: &Request<Ticket>) -> Result<QueryJson, Box<Status>> {
    serde_json::from_slice::<QueryJson>(&req.get_ref().ticket)
        .map_err(|err| Box::new(Status::internal(err.to_string())))
}

/// Set in a ticket from a querier that reads uploaded files by itself. It is
/// the time range of the query, which the other times in the ticket only give
/// by the clock of the node that reads them.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StagedRowsTicket {
    staged_rows: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

/// The time range of a ticket that asks for staged rows only.
pub fn staged_rows_range(ticket: &Ticket) -> Option<TimeRange> {
    let ticket: StagedRowsTicket = serde_json::from_slice(&ticket.ticket).ok()?;
    ticket
        .staged_rows
        .map(|(start, end)| TimeRange::new(start, end))
}

pub async fn run_do_get_rpc(
    im: IngestorMetadata,
    ticket: String,
) -> Result<Vec<RecordBatch>, Status> {
    let answer = do_get(&mut connect(&im).await?, &ticket).await?;
    Ok(answer.batches)
}

/// Opens a connection to the Flight port of `im`.
async fn connect(im: &IngestorMetadata) -> Result<FlightClient, Status> {
    let url = flight_address(im).ok_or_else(|| {
        Status::failed_precondition("The record of the ingestor has no usable address")
    })?;
    let tls = if url.scheme() == Some(&Scheme::HTTPS) {
        Some(flight_tls::node_config().await?)
    } else {
        None
    };
    connect_to(url, tls, &im.token).await
}

/// Where Flight listens on `im`, made of nothing but scheme, host and port. The
/// address of its HTTP server lacks the port if that is the scheme's default.
fn flight_address(im: &IngestorMetadata) -> Option<Uri> {
    let url = Url::parse(&im.domain_name).ok()?;
    let scheme = url.scheme();
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let port: u16 = im.flight_port.parse().ok()?;
    format!("{scheme}://{}:{port}", url.host_str()?)
        .parse()
        .ok()
}

/// Connects to `url`, over TLS if there are settings for it.
async fn connect_to(
    url: Uri,
    tls: Option<Arc<ClientConfig>>,
    token: &str,
) -> Result<FlightClient, Status> {
    // Without the adaptive window, which would start at 64 KB instead of these.
    let endpoint = |url| {
        Channel::builder(url)
            .initial_stream_window_size(16 * 1024 * 1024)
            .initial_connection_window_size(32 * 1024 * 1024)
            .tcp_nodelay(true)
    };
    let channel = match tls {
        Some(tls) => flight_tls::connect(url, tls, endpoint).await,
        None => endpoint(url).connect().await,
    }
    .map_err(|err| Status::from_error(Box::new(err)))?;

    let client = FlightClient::new(channel);
    let inn = client
        .into_inner()
        .accept_compressed(tonic::codec::CompressionEncoding::Gzip)
        .max_decoding_message_size(usize::MAX)
        .max_encoding_message_size(usize::MAX);

    let mut client = FlightClient::new_from_inner(inn);

    client.add_header("authorization", token)?;
    Ok(client)
}

async fn do_get(client: &mut FlightClient, ticket: &str) -> Result<RecentRows, Status> {
    read_answer(ask(client, ticket).await?).await
}

/// Asks for `ticket` and waits until the answer starts, or is a refusal.
async fn ask(client: &mut FlightClient, ticket: &str) -> Result<FlightRecordBatchStream, Status> {
    let ticket = Ticket {
        ticket: ticket.to_owned().into(),
    };
    Ok(client.do_get(ticket).await?)
}

async fn read_answer(mut answer: FlightRecordBatchStream) -> Result<RecentRows, Status> {
    let batches = (&mut answer).try_collect().await?;
    let covered = match answer.schema() {
        Some(schema) => StagedCoverage::of_answer(schema).map_err(|err| {
            Status::internal(format!("Cannot tell which files the answer covers: {err}"))
        })?,
        None => None,
    };
    Ok(RecentRows {
        batches,
        covered: covered.into_iter().collect(),
    })
}

/// Rows from ingestors.
#[derive(Debug, Default)]
pub struct RecentRows {
    pub batches: Vec<RecordBatch>,
    /// From each ingestor that sent its staged rows only. Others sent rows that
    /// are uploaded as well.
    pub covered: Vec<StagedCoverage>,
}

/// What to ask the ingestors for the recent rows of `stream`.
#[derive(Debug)]
pub struct RecentRowsRequest {
    pub stream: String,
    /// For the columns that a query reads.
    pub ticket: String,
    /// For whole rows, in case an ingestor cannot answer `ticket`. `None` if
    /// that asks for them already.
    pub whole_rows: Option<String>,
}

/// The rows of `stream_name` that `plan` reads and ingestors may still have.
/// `range` is the time range of `query`.
pub fn recent_rows_request(
    query: &QueryJson,
    range: &TimeRange,
    stream_name: &str,
    plan: &LogicalPlan,
    schema: &Schema,
    time_partition: Option<&str>,
) -> RecentRowsRequest {
    let ticket = |columns: &str| {
        serde_json::json!({
            "query": format!("select {columns} from \"{stream_name}\""),
            "startTime": query.start_time,
            "endTime": query.end_time,
            // Older ingestors ignore it.
            "stagedRows": [range.start, range.end],
        })
        .to_string()
    };
    let stream = stream_name.to_owned();
    let Some(columns) = referenced_columns(plan, schema, time_partition) else {
        return RecentRowsRequest {
            stream,
            ticket: ticket("*"),
            whole_rows: None,
        };
    };
    let columns = columns
        .iter()
        .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    RecentRowsRequest {
        stream,
        ticket: ticket(&columns),
        whole_rows: Some(ticket("*")),
    }
}

/// The ingestors to ask for recent rows of `stream_name`, which is what errors
/// are about.
///
/// Unlike [`get_node_info`](crate::handlers::http::cluster::get_node_info) it
/// does not leave out one whose record cannot be read: that would leave out
/// its rows as well.
pub async fn registered_ingestors(stream_name: &str) -> Result<Vec<NodeMetadata>, Status> {
    // As in `get_node_info`: a standalone node has no others to ask, whatever
    // records its store still holds.
    if PARSEABLE.options.mode == Mode::All {
        return Ok(Vec::new());
    }
    let records = PARSEABLE
        .metastore
        .get_node_metadata(NodeType::Ingestor, &None)
        .await
        .map_err(|err| Status::failed_precondition(err.to_string()))?;
    read_ingestors(stream_name, &records)
}

/// Records hold credentials, so neither the log nor the client gets to see
/// what is in one that cannot be read.
fn read_ingestors(stream_name: &str, records: &[Bytes]) -> Result<Vec<NodeMetadata>, Status> {
    let options = &PARSEABLE.options;
    let mut ingestors = Vec::with_capacity(records.len());
    for record in records {
        match NodeMetadata::from_bytes(record, options.flight_port, options.query_grpc_port) {
            Ok(ingestor) => ingestors.push(ingestor),
            Err(err) => {
                let reason = match err.downcast_ref().map(serde_json::Error::classify) {
                    Some(Category::Data) => "a field is missing or has another type",
                    _ => "it is not JSON",
                };
                tracing::error!(
                    stream = stream_name,
                    "Flight query failed: the record of an ingestor, {} bytes long, cannot be \
                     read: {reason}. It is one of the objects \
                     {PARSEABLE_ROOT_DIRECTORY}/{}.*.json in the store. Delete it there, as \
                     removing a node from the cluster needs a readable record. If the ingestor \
                     is still in use, restart it right after that: it is not asked for its \
                     rows again until it writes a new record, which it does when it starts",
                    record.len(),
                    NodeType::Ingestor,
                );
            }
        }
    }
    if ingestors.len() < records.len() {
        return Err(Status::internal(format!(
            "Recent rows of {stream_name} are incomplete: the record of an ingestor cannot be read"
        )));
    }
    Ok(ingestors)
}

/// Asks every ingestor for its recent rows of every dataset in `requests`, all
/// at once up to [`INGESTOR_FANOUT`]. The answer has the rows of each dataset,
/// in the order of `ingestors`.
///
/// An ingestor that does not answer may hold rows that are nowhere else, and
/// nothing here can tell a dead one that was never removed from the cluster
/// from a live one that is restarting. So one failure fails the whole call:
/// the status names every ingestor that failed, and the causes are logged.
pub async fn run_do_get_rpc_on_all(
    ingestors: &[IngestorMetadata],
    requests: &[RecentRowsRequest],
) -> Result<Vec<RecentRows>, Status> {
    let mut questions = Vec::with_capacity(requests.len() * ingestors.len());
    for request in requests {
        questions.extend(ingestors.iter().map(|im| async move {
            let answer = recent_rows(im, request).await;
            answer.map_err(|status| (im.clone(), status))
        }));
    }
    let mut answers = stream::iter(questions).buffered(INGESTOR_FANOUT);

    let mut rows = Vec::with_capacity(requests.len());
    let mut failures: Vec<Status> = Vec::new();
    for request in requests {
        let mut of_stream = RecentRows::default();
        let mut failed = Vec::new();
        for _ in ingestors {
            match answers.next().await.expect("an answer to every question") {
                Ok(mut answer) => {
                    of_stream.batches.append(&mut answer.batches);
                    of_stream.covered.append(&mut answer.covered);
                }
                Err(failure) => failed.push(failure),
            }
        }
        if !failed.is_empty() {
            failures.push(ingestors_failed(&request.stream, &failed));
        }
        rows.push(of_stream);
    }
    let Some(first) = failures.first() else {
        return Ok(rows);
    };
    // One that is not just unavailable needs a look, whichever dataset it is.
    let code = failures
        .iter()
        .map(Status::code)
        .find(|code| *code != Code::Unavailable)
        .unwrap_or(first.code());
    let messages: Vec<_> = failures.iter().map(Status::message).collect();
    Err(Status::new(code, messages.join("; ")))
}

/// Asks one ingestor for the ticket of `request`, and for whole rows if it
/// refuses that query itself, such as one that has not seen a requested column
/// yet. One that is too busy or out of memory is not asked again, least of all
/// for more.
async fn recent_rows(
    im: &IngestorMetadata,
    request: &RecentRowsRequest,
) -> Result<RecentRows, Status> {
    let mut client = connect(im).await?;
    let refusal = match ask(&mut client, &request.ticket).await {
        // An answer that breaks off had rows to send, whatever the schema says.
        Ok(answer) => return read_answer(answer).await,
        // What the ingestor itself says has no source, see `ingestors_failed`.
        Err(status) if status.code() == Code::Internal && status.source().is_none() => status,
        Err(status) => return Err(status),
    };
    // An ingestor that never received the stream refuses too. Every row has a
    // timestamp, so without the stream, or without any column, it has no rows.
    let stream = FlightDescriptor::new_path(vec![request.stream.clone()]);
    match client.get_schema(stream).await.map_err(Status::from) {
        Ok(schema) if schema.fields().is_empty() => return Ok(RecentRows::default()),
        Err(status) if status.code() == Code::FailedPrecondition => {
            return Ok(RecentRows::default());
        }
        _ => {}
    }
    match &request.whole_rows {
        Some(whole_rows) if refuses_query(&refusal) => do_get(&mut client, whole_rows).await,
        _ => Err(refusal),
    }
}

/// The address the cluster knows `im` by, without credentials: what an
/// operator needs to find the node, or to remove it from the cluster. That
/// takes an address without a scheme for one with `http`.
fn node_name(im: &IngestorMetadata) -> Option<String> {
    let url = node_url(&im.domain_name)?;
    Some(match url.scheme() {
        "http" => url[url::Position::BeforeHost..url::Position::AfterPort].into(),
        _ => url.into(),
    })
}

/// Logs why each of `failed` failed. The client learns which nodes they are
/// and what kind of failure it was, but not what the nodes or the network said.
fn ingestors_failed(stream_name: &str, failed: &[(IngestorMetadata, Status)]) -> Status {
    let mut code = Code::Unavailable;
    let mut nodes = Vec::with_capacity(failed.len());
    for (im, status) in failed {
        let (node, removal) = match node_name(im) {
            Some(name) => {
                let encoded: String = byte_serialize(name.as_bytes()).collect();
                let removal = format!("with DELETE {}/cluster/{encoded} on a querier", base_path());
                (name, removal)
            }
            None => (
                format!("with id {}", im.node_id),
                format!("by deleting its record {}", im.file_path()),
            ),
        };
        tracing::error!(
            stream = stream_name,
            code = ?status.code(),
            "Flight query failed: no recent rows from ingestor {node}: {}. \
             If the node is gone for good, remove it {removal}",
            causes(status)
        );
        let reason = match status.code() {
            // Only errors of the connection have a source here. They can have
            // any code; what a node answers comes without one.
            _ if status.source().is_some() => "cannot be reached",
            Code::Unavailable | Code::DeadlineExceeded | Code::Cancelled => "is not available",
            Code::ResourceExhausted => "is overloaded",
            // Not passed on as such: the client's own credentials are fine.
            Code::Unauthenticated | Code::PermissionDenied => {
                code = Code::Internal;
                "refuses this node's credentials"
            }
            _ => {
                code = Code::Internal;
                "failed to answer"
            }
        };
        nodes.push(format!("ingestor {node} {reason}"));
    }
    Status::new(
        code,
        format!(
            "Recent rows of {stream_name} are incomplete: {}",
            nodes.join(", ")
        ),
    )
}

/// The message of `status` and those of its sources. By itself, an error of
/// the connection says no more than "transport error".
fn causes(status: &Status) -> String {
    let mut causes = vec![status.message().to_owned()];
    let mut source = status.source();
    while let Some(err) = source {
        let cause = err.to_string();
        if !causes.contains(&cause) {
            causes.push(cause);
        }
        source = err.source();
    }
    causes.join(": ")
}

/// What a node says, with [`Code::Internal`], when it cannot plan a query, for
/// example because it does not know a column. Failures to run a query have the
/// same code. Older nodes send this text too, so it must stay as it is.
pub const QUERY_REFUSED: &str = "Failed to parse query";

fn refuses_query(status: &Status) -> bool {
    status.code() == Code::Internal && status.message() == QUERY_REFUSED
}

/// Ingestors asked at the same time by one query.
const INGESTOR_FANOUT: usize = 16;

/// Concatenates and aligns temporary batches returned by ingestors to the
/// stream's persisted schema without mutating global stream staging.
pub fn prepare_temporary_batch(
    stream_name: &str,
    minute_result: Vec<&RecordBatch>,
) -> Result<RecordBatch, Status> {
    let schema = PARSEABLE
        .get_stream(stream_name, &None)
        .map_err(|err| Status::failed_precondition(format!("Metadata Error: {err}")))?
        .get_schema();
    concat_ingestor_batches(&schema, minute_result)
        .map_err(|err| Status::failed_precondition(format!("ArrowError: {err}")))
}

/// all the records from the ingesters are concatinated into one event and pushed to memory
pub async fn append_temporary_events(
    stream_name: &str,
    minute_result: Vec<&RecordBatch>,
) -> Result<
    //Vec<Event>
    Event,
    Status,
> {
    let schema = PARSEABLE
        .get_stream(stream_name, &None)
        .map_err(|err| Status::failed_precondition(format!("Metadata Error: {err}")))?
        .get_schema();
    let rb = concat_ingestor_batches(&schema, minute_result)
        .map_err(|err| Status::failed_precondition(format!("ArrowError: {err}")))?;

    let event = push_logs_unchecked(rb, stream_name)
        .await
        .map_err(|err| Status::internal(err.to_string()))?;
    Ok(event)
}

/// Ingestors send the SQL result schema. Temporary events must use the
/// persisted stream schema, including offset strings on streams that use
/// string views for queries. Older ingestors can still send offset strings.
fn concat_ingestor_batches(
    schema: &SchemaRef,
    batches: Vec<&RecordBatch>,
) -> Result<RecordBatch, ArrowError> {
    if batches.iter().all(|b| b.schema_ref() == schema) {
        return concat_batches(schema, batches);
    }
    let wire_schema = advertised_flight_schema(schema);
    let mut adapter = super::batch_adapter::BatchAdapter::new(wire_schema);
    let adapted = batches
        .into_iter()
        .map(|batch| {
            if batch.schema_ref() == schema {
                return Ok(batch.clone());
            }
            // Older ingestors can send views on the wire. Align by field name
            // before restoring the stream's native types (which can contain views).
            let normalized = batch_with_flight_types(
                batch.clone(),
                &materialized_flight_schema(batch.schema_ref()),
            )?;
            let aligned = adapter.adapt(&normalized)?;
            batch_with_flight_types(aligned, schema)
        })
        .collect::<Result<Vec<_>, ArrowError>>()?;
    concat_batches(schema, &adapted)
}

pub fn send_to_ingester(start: i64, end: i64) -> bool {
    needs_ingestor_hop(PARSEABLE.options.mode, start, end)
}

/// Whether a Flight query has to pull recent rows from the ingestors first.
/// Only a query or prism node keeps none of the recent rows itself. A
/// standalone node has them in its own staging, so it never takes the hop,
/// whatever ingestor metadata its store may still hold.
fn needs_ingestor_hop(mode: Mode, start: i64, end: i64) -> bool {
    if !matches!(mode, Mode::Query | Mode::Prism) {
        return false;
    }

    let filter_start = lit_timestamp_milli(
        start, //query.start.timestamp_millis()
    );
    let filter_end = lit_timestamp_milli(
        end, //query.end.timestamp_millis()
    );

    let expr_left = Expr::Column(datafusion::common::Column {
        relation: None,
        name: "p_timestamp".to_owned(),
        spans: Spans::new(),
    });

    let ex1 = BinaryExpr::new(
        Box::new(expr_left.clone()),
        datafusion::logical_expr::Operator::Gt,
        Box::new(filter_start),
    );
    let ex2 = BinaryExpr::new(
        Box::new(expr_left),
        datafusion::logical_expr::Operator::Lt,
        Box::new(filter_end),
    );
    let time_filters =
        extract_primary_filter(&[Expr::BinaryExpr(ex1), Expr::BinaryExpr(ex2)], &None);
    is_within_staging_window(&time_filters)
}

fn lit_timestamp_milli(time: i64) -> Expr {
    Expr::Literal(ScalarValue::TimestampMillisecond(Some(time), None), None)
}

/// Streaming variant of into_flight_data. Converts a DataFusion record batch
/// stream directly into Flight data without materializing all batches in memory.
pub fn into_flight_data_stream(
    stream: datafusion::execution::SendableRecordBatchStream,
) -> Result<Response<DoGetStream>, Box<Status>> {
    let record_stream = stream.map_err(|e| {
        arrow_flight::error::FlightError::Arrow(arrow_schema::ArrowError::ExternalError(Box::new(
            e,
        )))
    });

    encode_flight_batches(record_stream, None)
}

pub fn into_flight_data(records: Vec<RecordBatch>) -> Result<Response<DoGetStream>, Box<Status>> {
    encode_flight_batches(futures::stream::iter(records.into_iter().map(Ok)), None)
}

/// Staged rows, for a querier that reads all files but those of `coverage`.
pub fn into_staged_flight_data(
    records: Vec<RecordBatch>,
    coverage: &StagedCoverage,
) -> Result<Response<DoGetStream>, Box<Status>> {
    // It has to get there without any rows, too.
    let schema = match records.first() {
        Some(batch) => coverage.add_to(&materialized_flight_schema(batch.schema_ref())),
        None => coverage.add_to(&Schema::empty()),
    };
    encode_flight_batches(
        futures::stream::iter(records.into_iter().map(Ok)),
        Some(schema),
    )
}

fn flight_field(field: &FieldRef) -> FieldRef {
    let ty = flight_type(field.data_type());
    if &ty == field.data_type() {
        Arc::clone(field)
    } else {
        Arc::new(field.as_ref().clone().with_data_type(ty))
    }
}

fn flight_type(ty: &DataType) -> DataType {
    use DataType::*;
    match ty {
        Utf8View => Utf8,
        BinaryView => Binary,
        Struct(fields) => Struct(fields.iter().map(flight_field).collect()),
        List(f) => List(flight_field(f)),
        LargeList(f) => LargeList(flight_field(f)),
        FixedSizeList(f, size) => FixedSizeList(flight_field(f), *size),
        ListView(f) => ListView(flight_field(f)),
        LargeListView(f) => LargeListView(flight_field(f)),
        Map(f, sorted) => Map(flight_field(f), *sorted),
        Dictionary(keys, values) => Dictionary(keys.clone(), Box::new(flight_type(values))),
        RunEndEncoded(ends, values) => RunEndEncoded(ends.clone(), flight_field(values)),
        Union(fields, mode) => Union(
            fields.iter().map(|(id, f)| (id, flight_field(f))).collect(),
            *mode,
        ),
        other => other.clone(),
    }
}

fn materialized_flight_schema(schema: &SchemaRef) -> SchemaRef {
    let fields: arrow_schema::Fields = schema.fields().iter().map(flight_field).collect();
    if &fields == schema.fields() {
        Arc::clone(schema)
    } else {
        Arc::new(Schema::new_with_metadata(fields, schema.metadata.clone()))
    }
}

/// Advertise exactly the types the Flight encoder emits, including its normal
/// dictionary hydration after byte views have been materialized.
pub(crate) fn advertised_flight_schema(schema: &SchemaRef) -> SchemaRef {
    FlightDataEncoderBuilder::new()
        .with_schema(materialized_flight_schema(schema))
        .build(stream::empty())
        .known_schema()
        .expect("an encoder constructed with a schema has a known schema")
}

// IPC writes every backing buffer attached to a byte-view array, including
// bytes outside a filtered or sliced result. Copy only the referenced values
// before Flight measures and splits the batch. All container buffers continue
// to address the same child rows, including dictionary keys and union type IDs.
fn flight_column(column: &ArrayRef, target: &DataType) -> Result<ArrayRef, ArrowError> {
    if column.data_type() == target {
        return Ok(Arc::clone(column));
    }
    // Arrow's cast handles byte layouts, dictionary hydration and list
    // offset widths. It does not implement Union-to-Union casts, including
    // for a union nested inside another container.
    if arrow::compute::can_cast_types(column.data_type(), target) {
        return arrow::compute::cast(column, target);
    }
    use DataType::*;
    let data = column.to_data();
    if data.child_data().is_empty()
        || std::mem::discriminant(column.data_type()) != std::mem::discriminant(target)
    {
        return Err(ArrowError::CastError(format!(
            "Cannot materialize {} as {target}",
            column.data_type()
        )));
    }
    let children = data
        .child_data()
        .iter()
        .enumerate()
        .map(|(i, child)| {
            let target_child = match target {
                Struct(fields) => fields[i].data_type(),
                Union(fields, _) => fields.get(i).unwrap().1.data_type(),
                Dictionary(_, values) => values,
                List(f)
                | LargeList(f)
                | FixedSizeList(f, _)
                | Map(f, _)
                | ListView(f)
                | LargeListView(f) => f.data_type(),
                RunEndEncoded(ends, values) => {
                    if i == 0 {
                        ends.data_type()
                    } else {
                        values.data_type()
                    }
                }
                _ => {
                    return Err(ArrowError::CastError(format!(
                        "Cannot materialize {} as {target}",
                        column.data_type()
                    )));
                }
            };
            flight_column(&make_array(child.clone()), target_child).map(|arr| arr.to_data())
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(make_array(
        data.into_builder()
            .data_type(target.clone())
            .child_data(children)
            .build()?,
    ))
}

fn batch_with_flight_types(
    batch: RecordBatch,
    target: &SchemaRef,
) -> Result<RecordBatch, ArrowError> {
    if batch.schema_ref() == target {
        return Ok(batch);
    }
    let columns = batch
        .columns()
        .iter()
        .zip(target.fields())
        .map(|(col, field)| flight_column(col, field.data_type()))
        .collect::<Result<_, _>>()?;
    RecordBatch::try_new_with_options(
        Arc::clone(target),
        columns,
        &RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
    )
}

fn encode_flight_batches(
    input: impl Stream<Item = Result<RecordBatch, arrow_flight::error::FlightError>> + Send + 'static,
    schema: Option<SchemaRef>,
) -> Result<Response<DoGetStream>, Box<Status>> {
    let write_options = IpcWriteOptions::default()
        .try_with_compression(Some(arrow_ipc::CompressionType(1)))
        .map_err(|err| Status::failed_precondition(err.to_string()))?;
    let mut schemas: Option<(SchemaRef, SchemaRef)> = None;
    let stream = input.map(move |result| {
        let batch = result?;
        let source = batch.schema_ref();
        if schemas
            .as_ref()
            .is_none_or(|(previous, _)| previous != source)
        {
            schemas = Some((Arc::clone(source), materialized_flight_schema(source)));
        }
        Ok(batch_with_flight_types(
            batch,
            &schemas.as_ref().unwrap().1,
        )?)
    });
    let mut encoder = FlightDataEncoderBuilder::new()
        .with_max_flight_data_size(4 * 1024 * 1024)
        .with_options(write_options);
    if let Some(schema) = schema {
        encoder = encoder.with_schema(schema);
    }
    let encoded = encoder
        .build(stream)
        .map_err(|err| Status::unknown(err.to_string()));
    Ok(Response::new(Box::pin(encoded)))
}

#[cfg(test)]
#[path = "flight_client_tests.rs"]
mod client_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn both_flight_encoders_send_only_visible_string_and_binary_values() {
        use arrow_array::{BinaryViewArray, StringViewArray, StructArray};
        use arrow_flight::decode::FlightRecordBatchStream;
        use arrow_schema::Field;
        use datafusion::physical_plan::stream::RecordBatchStreamAdapter;

        let sliced = |hidden: &str| {
            let text: ArrayRef = Arc::new(StringViewArray::from(vec![
                Some(hidden),
                Some("the selected long string"),
                None,
            ]));
            let bytes: ArrayRef = Arc::new(BinaryViewArray::from_iter([
                Some(hidden.as_bytes()),
                Some(b"the selected long bytes".as_slice()),
                None,
            ]));
            let nested: ArrayRef = Arc::new(StructArray::from(vec![(
                Arc::new(Field::new("bytes", DataType::BinaryView, true)),
                bytes,
            )]));
            RecordBatch::try_from_iter([("text", text), ("nested", nested)])
                .unwrap()
                .slice(1, 2)
        };
        let selected = sliced("unselected backing data A");
        let wire = batch_with_flight_types(
            selected.clone(),
            &materialized_flight_schema(selected.schema_ref()),
        )
        .unwrap();
        assert_eq!(wire.schema().field(0).data_type(), &DataType::Utf8);
        assert_eq!(
            wire.schema().field(1).data_type(),
            &DataType::Struct(vec![Field::new("bytes", DataType::Binary, true)].into())
        );
        let messages = |batch: RecordBatch, streaming| async move {
            let response = if streaming {
                let input =
                    RecordBatchStreamAdapter::new(batch.schema(), stream::iter([Ok(batch)]));
                into_flight_data_stream(Box::pin(input))
            } else {
                into_flight_data(vec![batch])
            }
            .unwrap();
            response.into_inner().try_collect::<Vec<_>>().await.unwrap()
        };
        let expected = messages(wire.clone(), false).await;
        for streaming in [false, true] {
            // Compare the complete compressed messages. Different discarded bytes
            // and a larger backing buffer must produce exactly the same wire data.
            assert_eq!(messages(selected.clone(), streaming).await, expected);
            assert_eq!(
                messages(sliced(&"discard this payload ".repeat(2048)), streaming).await,
                expected
            );
        }
        let decoded = FlightRecordBatchStream::new_from_flight_data(stream::iter(
            expected.into_iter().map(Ok),
        ))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
        assert_eq!(
            decoded[0].schema(),
            advertised_flight_schema(selected.schema_ref())
        );
        assert_eq!(
            decoded[0].schema(),
            advertised_flight_schema(wire.schema_ref())
        );
        assert_eq!(
            concat_ingestor_batches(selected.schema_ref(), vec![&decoded[0]]).unwrap(),
            selected
        );
        assert_eq!(decoded, [wire]);
    }

    #[test]
    fn mixed_ingestor_versions_deliver_the_persisted_event_schema() {
        use arrow_array::{StringArray, StringViewArray};
        let offsets = RecordBatch::try_from_iter([(
            "message",
            Arc::new(StringArray::from(vec![Some("old"), None])) as ArrayRef,
        )])
        .unwrap();
        let views = RecordBatch::try_from_iter([(
            "message",
            Arc::new(StringViewArray::from(vec![
                Some("new ingestor message"),
                None,
            ])) as ArrayRef,
        )])
        .unwrap();
        let combined = concat_ingestor_batches(&offsets.schema(), vec![&views, &offsets]).unwrap();
        assert_eq!(combined.schema(), offsets.schema());
        assert_eq!(
            combined
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            [Some("new ingestor message"), None, Some("old"), None]
        );
    }

    #[test]
    fn nested_flight_views_preserve_container_types_and_field_metadata() {
        use arrow_schema::Field;
        let schema = |string, binary| {
            let text = Arc::new(Field::new("item", string, true).with_metadata(
                std::collections::HashMap::from([("unit".into(), "name".into())]),
            ));
            let pair = Arc::new(Field::new_struct(
                "entries",
                vec![
                    Field::new("key", binary, false),
                    Field::new_list("values", text.clone(), true),
                ],
                false,
            ));
            Arc::new(Schema::new(vec![
                Field::new("lists", DataType::LargeList(text.clone()), true),
                Field::new("pairs", DataType::FixedSizeList(text, 2), true),
                Field::new("map", DataType::Map(pair, false), false),
            ]))
        };
        let original = RecordBatch::new_empty(schema(DataType::Utf8View, DataType::BinaryView));
        let expected = RecordBatch::new_empty(schema(DataType::Utf8, DataType::Binary));
        assert_eq!(
            batch_with_flight_types(
                original.clone(),
                &materialized_flight_schema(original.schema_ref())
            )
            .unwrap(),
            expected
        );
    }

    #[test]
    fn only_query_and_prism_nodes_ask_ingestors_for_recent_rows() {
        let now = chrono::Utc::now().timestamp_millis();
        let recent = (now - 60_000, now);
        for mode in [Mode::Query, Mode::Prism] {
            assert!(needs_ingestor_hop(mode, recent.0, recent.1), "{mode:?}");
        }
        for mode in [Mode::All, Mode::Ingest, Mode::Index] {
            assert!(!needs_ingestor_hop(mode, recent.0, recent.1), "{mode:?}");
        }

        // Rows older than the staging window are in object storage already.
        let day = 24 * 60 * 60 * 1000;
        assert!(!needs_ingestor_hop(Mode::Query, now - 2 * day, now - day));
    }
}
