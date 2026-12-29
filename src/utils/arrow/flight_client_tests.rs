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

//! What the querier asks ingestors for, and how, against real sockets.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use arrow_array::{Array, Int64Array, RecordBatch};
use arrow_flight::{
    Action, ActionType, Criteria, Empty, FlightData, FlightDescriptor, FlightInfo,
    HandshakeRequest, HandshakeResponse, PollInfo, PutResult, SchemaResult, Ticket,
    flight_service_server::{FlightService, FlightServiceServer},
};
use arrow_schema::{DataType, Field, Schema};
use futures::stream::{self, BoxStream};
use tokio::{io::AsyncReadExt, net::TcpListener, sync::Barrier};
use tonic::{Request, Response, Status, Streaming, transport::Server};

use super::{into_flight_data, run_do_get_rpc, run_do_get_rpc_on_all};
use crate::handlers::http::modal::{IngestorMetadata, NodeType};

/// Answers every query with one row holding `value`, once `together` queries
/// are waiting.
struct Ingestor {
    value: i64,
    together: Arc<Barrier>,
    asked: Arc<Mutex<Vec<Ticket>>>,
}

type Answer<T> = Result<Response<T>, Status>;

#[tonic::async_trait]
impl FlightService for Ingestor {
    type HandshakeStream = BoxStream<'static, Result<HandshakeResponse, Status>>;
    type ListFlightsStream = BoxStream<'static, Result<FlightInfo, Status>>;
    type DoGetStream = BoxStream<'static, Result<FlightData, Status>>;
    type DoPutStream = BoxStream<'static, Result<PutResult, Status>>;
    type DoActionStream = BoxStream<'static, Result<arrow_flight::Result, Status>>;
    type ListActionsStream = BoxStream<'static, Result<ActionType, Status>>;
    type DoExchangeStream = BoxStream<'static, Result<FlightData, Status>>;

    async fn do_get(&self, request: Request<Ticket>) -> Answer<Self::DoGetStream> {
        let ticket = request.into_inner();
        self.asked.lock().unwrap().push(ticket.clone());
        if ticket.ticket == "unknown column" {
            // The text of older ingestors, not the constant.
            return Err(Status::internal("Failed to parse query"));
        }
        if ticket.ticket == "too much" {
            return Err(Status::internal("Query timed out"));
        }
        self.together.wait().await;
        let value = Arc::new(Int64Array::from(vec![self.value])) as _;
        let batch = RecordBatch::try_from_iter([("value", value)]).unwrap();
        into_flight_data(vec![batch]).map_err(|status| *status)
    }

    async fn handshake(
        &self,
        _: Request<Streaming<HandshakeRequest>>,
    ) -> Answer<Self::HandshakeStream> {
        unimplemented!()
    }
    async fn list_flights(&self, _: Request<Criteria>) -> Answer<Self::ListFlightsStream> {
        unimplemented!()
    }
    async fn poll_flight_info(&self, _: Request<FlightDescriptor>) -> Answer<PollInfo> {
        unimplemented!()
    }
    async fn get_flight_info(&self, _: Request<FlightDescriptor>) -> Answer<FlightInfo> {
        unimplemented!()
    }
    async fn get_schema(&self, _: Request<FlightDescriptor>) -> Answer<SchemaResult> {
        unimplemented!()
    }
    async fn do_put(&self, _: Request<Streaming<FlightData>>) -> Answer<Self::DoPutStream> {
        unimplemented!()
    }
    async fn do_action(&self, _: Request<Action>) -> Answer<Self::DoActionStream> {
        unimplemented!()
    }
    async fn list_actions(&self, _: Request<Empty>) -> Answer<Self::ListActionsStream> {
        unimplemented!()
    }
    async fn do_exchange(
        &self,
        _: Request<Streaming<FlightData>>,
    ) -> Answer<Self::DoExchangeStream> {
        unimplemented!()
    }
}

/// Starts `ingestor` on a free port.
async fn start(ingestor: Ingestor) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = stream::unfold(listener, |listener| async {
        let socket = listener.accept().await.map(|(socket, _)| socket);
        Some((socket, listener))
    });
    tokio::spawn(
        Server::builder()
            .add_service(FlightServiceServer::new(ingestor))
            .serve_with_incoming(incoming),
    );
    port
}

fn metadata(port: u16) -> IngestorMetadata {
    IngestorMetadata::new(
        "0".into(),
        "http://127.0.0.1:0/".into(),
        "bucket".into(),
        "node",
        "password",
        format!("node-{port}"),
        port.to_string(),
        None,
        NodeType::Ingestor,
    )
}

fn values(batches: &[RecordBatch]) -> Vec<i64> {
    batches
        .iter()
        .flat_map(|batch| {
            let column = batch.column(0).as_any().downcast_ref::<Int64Array>();
            column.unwrap().values().to_vec()
        })
        .collect()
}

/// An ingestor may send this much before it hears back. With the default of
/// 64 KB a large answer waits for many round trips.
#[tokio::test]
async fn ingestors_may_send_megabytes_ahead() {
    const PREFACE: usize = 24;
    const SETTINGS: u8 = 4;
    const WINDOW_UPDATE: u8 = 8;
    const INITIAL_WINDOW_SIZE: [u8; 2] = [0, 4];

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(run_do_get_rpc(metadata(port), "{}".into()));
    let (mut client, _) = listener.accept().await.unwrap();
    client.read_exact(&mut [0; PREFACE]).await.unwrap();
    // What HTTP/2 starts with: one window per stream, one for the connection.
    let mut windows = (65_535, 65_535);
    let announced = async {
        while windows != (16 << 20, 32 << 20) {
            let mut header = [0; 9];
            client.read_exact(&mut header).await.unwrap();
            let [a, b, c, kind, _, stream @ ..] = header;
            let mut payload = vec![0; u32::from_be_bytes([0, a, b, c]) as usize];
            client.read_exact(&mut payload).await.unwrap();
            let number = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().unwrap());
            match kind {
                SETTINGS => {
                    for setting in payload.chunks(6) {
                        if setting[..2] == INITIAL_WINDOW_SIZE {
                            windows.0 = number(&setting[2..]);
                        }
                    }
                }
                WINDOW_UPDATE if stream == [0; 4] => windows.1 += number(&payload),
                _ => {}
            }
        }
    };
    let announced = tokio::time::timeout(Duration::from_secs(5), announced).await;
    assert!(announced.is_ok(), "the windows stayed at {windows:?} bytes");
}

#[tokio::test]
async fn ingestors_are_asked_together_and_answer_in_order() {
    // No ingestor answers before all three have been asked.
    let together = Arc::new(Barrier::new(3));
    let mut nodes = Vec::new();
    for value in [3, 1, 2] {
        let ingestor = Ingestor {
            value,
            together: together.clone(),
            asked: Arc::default(),
        };
        nodes.push(metadata(start(ingestor).await));
    }
    let unreachable = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    nodes.insert(1, metadata(unreachable));
    let answers = run_do_get_rpc_on_all(nodes, "{}", None);
    let answers = tokio::time::timeout(Duration::from_secs(20), answers)
        .await
        .expect("ingestors were asked one after the other");
    assert!(answers[1].is_err());
    let rows: Vec<_> = answers.into_iter().flatten().flatten().collect();
    assert_eq!(values(&rows), [3, 1, 2]);
}

/// An ingestor answers for its own schema, which can lack a column that only
/// others have received. Its rows must not go missing over that.
#[tokio::test]
async fn ingestor_that_lacks_a_column_is_asked_for_whole_rows() {
    let asked = Arc::<Mutex<Vec<Ticket>>>::default();
    let ingestor = Ingestor {
        value: 5,
        together: Arc::new(Barrier::new(1)),
        asked: asked.clone(),
    };
    let ingestor = metadata(start(ingestor).await);
    let ask =
        |ticket, whole_rows| run_do_get_rpc_on_all(vec![ingestor.clone()], ticket, whole_rows);
    assert!(ask("unknown column", None).await[0].is_err());
    let answers = ask("unknown column", Some("{}")).await;
    assert_eq!(values(answers[0].as_ref().unwrap()), [5]);
    // It knows the columns but could not answer, so it is not asked for more.
    assert!(ask("too much", Some("{}")).await[0].is_err());
    let asked: Vec<_> = asked.lock().unwrap().drain(..).map(|t| t.ticket).collect();
    assert_eq!(
        asked,
        ["unknown column", "unknown column", "{}", "too much"]
    );
}

#[tokio::test]
async fn ingestors_are_asked_for_the_columns_a_query_reads() {
    use datafusion::{datasource::empty::EmptyTable, prelude::SessionContext};
    let column = |name: &str| Field::new(name, DataType::Utf8, true);
    let schema = Arc::new(Schema::new(vec![
        column("p_timestamp"),
        column("B \"q\" c.d"),
        column("unused"),
    ]));
    let ctx = SessionContext::new();
    ctx.register_table("logs", Arc::new(EmptyTable::new(schema.clone())))
        .unwrap();
    let tickets = async |sql: &str| {
        let query = serde_json::json!({"query": sql, "startTime": "10m", "endTime": "now"});
        let query = serde_json::from_value(query).unwrap();
        let plan = ctx.state().create_logical_plan(sql).await.unwrap();
        let asked_for = |ticket: String| {
            let ticket: serde_json::Value = serde_json::from_str(&ticket).unwrap();
            assert_eq!(
                (&ticket["startTime"], &ticket["endTime"]),
                (&"10m".into(), &"now".into())
            );
            ticket["query"].as_str().unwrap().to_owned()
        };
        let (ticket, whole_rows) = super::recent_rows_tickets(&query, "logs", &plan, &schema, None);
        (asked_for(ticket), whole_rows.map(asked_for))
    };
    let whole_rows = r#"select * from "logs""#.to_owned();
    assert_eq!(
        tickets(r#"select max("B ""q"" c.d") from logs"#).await,
        (
            r#"select "p_timestamp", "B ""q"" c.d" from "logs""#.to_owned(),
            Some(whole_rows.clone())
        )
    );
    assert_eq!(tickets("select * from logs").await, (whole_rows, None));
}

#[test]
fn columns_an_ingestor_did_not_send_read_as_null() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("unused", DataType::Utf8View, true),
        Field::new("value", DataType::Int64, true),
    ]));
    let answer = Arc::new(Int64Array::from(vec![4])) as _;
    let answer = RecordBatch::try_from_iter([("value", answer)]).unwrap();
    let rows = super::concat_ingestor_batches(&schema, vec![&answer]).unwrap();
    assert_eq!(rows.schema(), schema);
    assert_eq!(rows.column(0).null_count(), 1);
    assert_eq!(values(&[rows.project(&[1]).unwrap()]), [4]);
}
