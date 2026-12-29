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
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use arrow_array::{Array, Int64Array, RecordBatch};
use arrow_flight::{
    Action, ActionType, Criteria, Empty, FlightData, FlightDescriptor, FlightInfo,
    HandshakeRequest, HandshakeResponse, PollInfo, PutResult, SchemaAsIpc, SchemaResult, Ticket,
    flight_service_server::{FlightService, FlightServiceServer},
};
use arrow_ipc::writer::IpcWriteOptions;
use arrow_schema::{DataType, Field, Schema};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Barrier,
};
use tonic::{Code, Request, Response, Status, Streaming, transport::Server};

use super::{RecentRowsRequest, flight_tls, read_ingestors, run_do_get_rpc, run_do_get_rpc_on_all};
use crate::{
    handlers::{
        airplane::server_builder,
        http::modal::{IngestorMetadata, NodeType},
    },
    query::staged_rows::StagedCoverage,
    utils::arrow::flight_test_certs,
};

/// Answers every query with one row holding `value`, once `together` queries
/// are waiting. Queries that `refuses` maps to a status get that instead.
struct Ingestor {
    value: i64,
    together: Arc<Barrier>,
    asked: Arc<Mutex<Vec<Ticket>>>,
    /// The columns of its stream, `None` if it has not seen the stream.
    columns: Option<Vec<Field>>,
    refuses: fn(&[u8]) -> Option<Status>,
    /// Ends its answers with an error, after the row.
    breaks_off: bool,
    /// What the schema of its answers says about them, if anything.
    metadata: HashMap<String, String>,
    /// How many queries wait for an answer, and the most that ever did.
    waiting: Arc<Mutex<(usize, usize)>>,
}

impl Ingestor {
    fn new(value: i64) -> Self {
        Self {
            value,
            together: Arc::new(Barrier::new(1)),
            asked: Arc::default(),
            columns: Some(vec![Field::new("value", DataType::Int64, true)]),
            // The text of older ingestors, not the constant.
            refuses: |ticket| match ticket {
                b"unknown column" => Some(Status::internal("Failed to parse query")),
                b"too much" => Some(Status::internal("Query timed out")),
                _ => None,
            },
            breaks_off: false,
            metadata: HashMap::new(),
            waiting: Arc::default(),
        }
    }

    /// Refuses the queries that `refuses` has a status for.
    fn refusing(refuses: fn(&[u8]) -> Option<Status>) -> Self {
        Self {
            refuses,
            ..Self::new(0)
        }
    }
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
        if let Some(status) = (self.refuses)(&ticket.ticket) {
            return Err(status);
        }
        {
            let mut waiting = self.waiting.lock().unwrap();
            waiting.0 += 1;
            waiting.1 = waiting.1.max(waiting.0);
        }
        self.together.wait().await;
        self.waiting.lock().unwrap().0 -= 1;
        let value = Arc::new(Int64Array::from(vec![self.value])) as _;
        let batch = RecordBatch::try_from_iter([("value", value)]).unwrap();
        let schema = batch.schema().as_ref().clone();
        let schema = schema.with_metadata(self.metadata.clone());
        let batches = futures::stream::iter([Ok(batch)]);
        let answer = super::encode_flight_batches(batches, Some(Arc::new(schema)));
        let answer = answer.map_err(|status| *status)?;
        let error = self.breaks_off.then(|| Err(Status::internal("private")));
        Ok(answer.map(|rows| rows.chain(stream::iter(error)).boxed()))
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
    async fn get_schema(&self, request: Request<FlightDescriptor>) -> Answer<SchemaResult> {
        assert_eq!(request.into_inner().path, ["logs"]);
        let columns = self.columns.clone();
        let columns = columns.ok_or(Status::failed_precondition("Stream not found: logs"))?;
        let (schema, options) = (Schema::new(columns), IpcWriteOptions::default());
        let schema = SchemaAsIpc::new(&schema, &options);
        Ok(Response::new(schema.try_into().unwrap()))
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
    start_on(Server::builder(), ingestor).await
}

async fn start_on(mut server: Server, ingestor: Ingestor) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = stream::unfold(listener, |listener| async {
        let socket = listener.accept().await.map(|(socket, _)| socket);
        Some((socket, listener))
    });
    tokio::spawn(
        server
            .add_service(FlightServiceServer::new(ingestor))
            .serve_with_incoming(incoming),
    );
    port
}

/// The recent rows of one dataset.
async fn rows_of(
    ingestors: Vec<IngestorMetadata>,
    stream: &str,
    ticket: &str,
    whole_rows: Option<&str>,
) -> Result<Vec<RecordBatch>, Status> {
    let request = RecentRowsRequest {
        stream: stream.to_owned(),
        ticket: ticket.to_owned(),
        whole_rows: whole_rows.map(str::to_owned),
    };
    let mut rows = run_do_get_rpc_on_all(&ingestors, &[request]).await?;
    assert_eq!(rows.len(), 1);
    Ok(rows.remove(0).batches)
}

fn metadata(port: u16) -> IngestorMetadata {
    IngestorMetadata::new(
        "0".into(),
        format!("http://127.0.0.1:{port}/"),
        "bucket".into(),
        "node",
        "password",
        format!("node-{port}"),
        port.to_string(),
        None,
        NodeType::Ingestor,
    )
}

/// Nodes register the address of their HTTP server, as `Url` spells it.
#[test]
fn flight_has_its_own_port_on_the_host_of_the_node() {
    let mut node = metadata(8002);
    for (registered, flight) in [
        (
            "https://node.example:443",
            Some("https://node.example:8002"),
        ),
        ("http://node.example:80", Some("http://node.example:8002")),
        (
            "https://node.example:8000",
            Some("https://node.example:8002"),
        ),
        ("http://10.0.0.7:8000", Some("http://10.0.0.7:8002")),
        (
            "http://[2001:db8::7]:8000",
            Some("http://[2001:db8::7]:8002"),
        ),
        (
            "https://[2001:db8::7]:443",
            Some("https://[2001:db8::7]:8002"),
        ),
        (
            "https://user:pass@node.example:443",
            Some("https://node.example:8002"),
        ),
        (
            "http://user@node.example:8000/path",
            Some("http://node.example:8002"),
        ),
        ("ftp://node.example:8000", None),
    ] {
        node.domain_name = url::Url::parse(registered).unwrap().to_string();
        let address = super::flight_address(&node).map(|url| url.to_string());
        let expected = flight.map(|url| format!("{url}/"));
        assert_eq!(address, expected, "{registered}");
    }
    node.domain_name = "http://node.example/".into();
    for port in ["", "65536", "8002/path", "1@other.example:8002"] {
        node.flight_port = port.into();
        assert_eq!(super::flight_address(&node), None, "{port}");
    }
}

/// Certificates are verified, against the CA certificates of this node too,
/// unless it is told to accept any.
#[tokio::test]
async fn https_ingestors_answer_over_tls() {
    let certs = flight_test_certs::write();
    let file = |name: &str| certs.path().join(name);
    let server = server_builder(Some(&file("node.pem")), Some(&file("node.key")), None);
    let port = start_on(server.unwrap(), Ingestor::new(5)).await;
    let ask = async |host: &str, ca_certs: Option<&str>, skip_verify| {
        let ca_certs = ca_certs.map(&file);
        let config = flight_tls::client_config(ca_certs.as_deref(), skip_verify).unwrap();
        let url = format!("https://{host}:{port}").parse().unwrap();
        let mut client = super::connect_to(url, Some(config.into()), "token").await?;
        super::do_get(&mut client, "{}").await
    };
    for (host, ca_certs, skip_verify, refused) in [
        ("127.0.0.1", Some("ca"), false, None),
        ("127.0.0.1", None, false, Some("UnknownIssuer")),
        ("localhost", Some("ca"), false, Some("not valid for name")),
        ("127.0.0.1", None, true, None),
        ("localhost", None, true, None),
    ] {
        let answer = ask(host, ca_certs, skip_verify).await;
        match refused {
            None => assert_eq!(values(&answer.unwrap().batches), [5]),
            Some(reason) => {
                let status = answer.unwrap_err();
                assert_eq!(status.code(), Code::Unavailable);
                let causes = super::causes(&status);
                assert!(causes.contains(reason), "{causes}");
            }
        }
    }
}

/// The HTTP server also presents the certificates of the trusted directory, so
/// the intermediate one can be there instead of in the certificate file.
#[tokio::test]
async fn https_ingestors_present_their_intermediate_certificates() {
    let certs = flight_test_certs::write();
    let file = |name: &str| certs.path().join(name);
    let (cert, key, trusted) = (file("leaf.pem"), file("node.key"), file("intermediate"));
    let config = Arc::new(flight_tls::client_config(Some(&file("ca")), false).unwrap());
    for (trusted, answers) in [(None, false), (Some(trusted.as_path()), true)] {
        let server = server_builder(Some(&cert), Some(&key), trusted).unwrap();
        let port = start_on(server, Ingestor::new(5)).await;
        let url = format!("https://127.0.0.1:{port}").parse().unwrap();
        match super::connect_to(url, Some(config.clone()), "token").await {
            Ok(mut client) => {
                assert!(answers);
                let rows = super::do_get(&mut client, "{}").await.unwrap();
                assert_eq!(values(&rows.batches), [5]);
            }
            Err(status) => {
                let causes = super::causes(&status);
                assert!(!answers && causes.contains("UnknownIssuer"), "{causes}");
            }
        }
    }
}

/// The token must not reach the network in the clear, whoever listens there.
#[tokio::test]
async fn https_ingestors_are_never_asked_in_plaintext() {
    crate::parseable::install_default_test_parseable();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut node = metadata(listener.local_addr().unwrap().port());
    node.domain_name = node.domain_name.replace("http:", "https:");
    let sent = async {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut sent = [0; 6];
        client.read_exact(&mut sent).await.unwrap();
        sent
    };
    let (sent, answer) = tokio::join!(sent, run_do_get_rpc(node, "{}".into()));
    // A handshake record with a client hello in it.
    assert_eq!((sent[0], sent[5]), (22, 1));
    assert_eq!(answer.unwrap_err().code(), Code::Unavailable);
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
            together: together.clone(),
            ..Ingestor::new(value)
        };
        nodes.push(metadata(start(ingestor).await));
    }
    let answers = rows_of(nodes, "logs", "{}", None);
    let rows = tokio::time::timeout(Duration::from_secs(20), answers)
        .await
        .expect("ingestors were asked one after the other");
    assert_eq!(values(&rows.unwrap()), [3, 1, 2]);
}

/// An ingestor answers for its own schema, which can lack a column that only
/// others have received. Its rows must not go missing over that.
#[tokio::test]
async fn ingestor_that_lacks_a_column_is_asked_for_whole_rows() {
    let ingestor = Ingestor::new(5);
    let asked = ingestor.asked.clone();
    let ingestor = metadata(start(ingestor).await);
    let ask = |ticket, whole_rows| rows_of(vec![ingestor.clone()], "logs", ticket, whole_rows);
    let refused = ask("unknown column", None).await;
    assert_eq!(refused.unwrap_err().code(), Code::Internal);
    let rows = ask("unknown column", Some("{}")).await;
    assert_eq!(values(&rows.unwrap()), [5]);
    // It knows the columns but could not answer, so it is not asked for more.
    let failed = ask("too much", Some("{}")).await;
    assert_eq!(failed.unwrap_err().code(), Code::Internal);
    let asked: Vec<_> = asked.lock().unwrap().drain(..).map(|t| t.ticket).collect();
    assert_eq!(
        asked,
        ["unknown column", "unknown column", "{}", "too much"]
    );
}

fn coverage(number: u64) -> StagedCoverage {
    let last = serde_json::json!({"directory": 7, "number": number});
    StagedCoverage {
        files: vec![format!("{number}.data.parquet")],
        last: serde_json::from_value(last).unwrap(),
    }
}

/// The files of an ingestor are left out only on its own word, which older
/// ones do not give. One that is asked again says what its second answer has.
#[tokio::test]
async fn ingestors_say_which_files_their_answers_cover() {
    let covering = |number| coverage(number).add_to(&Schema::empty()).metadata.clone();
    let with = |value, metadata| Ingestor {
        metadata,
        ..Ingestor::new(value)
    };
    let current = metadata(start(with(1, covering(3))).await);
    let older = metadata(start(with(2, HashMap::new())).await);
    let request = |ticket: &str| RecentRowsRequest {
        stream: "logs".to_owned(),
        ticket: ticket.to_owned(),
        whole_rows: Some("{}".to_owned()),
    };
    for ticket in ["{}", "unknown column"] {
        let ingestors = [older.clone(), current.clone()];
        let answers = run_do_get_rpc_on_all(&ingestors, &[request(ticket)]).await;
        let answers = answers.unwrap();
        assert_eq!(values(&answers[0].batches), [2, 1]);
        assert_eq!(answers[0].covered, [coverage(3)]);
    }

    // It covers something, so its rows cannot count as if it did not.
    let mut unreadable = covering(3);
    unreadable.values_mut().for_each(|json| *json = "{}".into());
    let unreadable = metadata(start(with(3, unreadable)).await);
    let answers = run_do_get_rpc_on_all(&[current, unreadable], &[request("{}")]).await;
    assert_eq!(answers.unwrap_err().code(), Code::Internal);
}

/// One that is starting has rows it cannot read yet, whatever it says about its
/// schema. So it is not taken for one without rows, nor asked for more.
#[tokio::test]
async fn ingestors_that_are_starting_have_rows() {
    for columns in [None, Some(Vec::new())] {
        let ingestor = Ingestor {
            columns,
            ..Ingestor::refusing(|_| Some(Status::unavailable("Starting")))
        };
        let asked = ingestor.asked.clone();
        let node = metadata(start(ingestor).await);
        let status = rows_of(vec![node], "logs", "{}", Some("whole")).await;
        let status = status.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable);
        assert!(status.message().ends_with("is not available"), "{status}");
        assert_eq!(asked.lock().unwrap().len(), 1);
    }
}

/// The limit is for all datasets of a query together, and none waits for the
/// answers to another.
#[tokio::test]
async fn ingestors_are_asked_for_several_datasets_at_once() {
    const FANOUT: usize = super::INGESTOR_FANOUT;
    let together = Arc::new(Barrier::new(FANOUT));
    let waiting = Arc::new(Mutex::default());
    let mut nodes = Vec::new();
    for value in 0..FANOUT as i64 / 2 {
        let ingestor = Ingestor {
            together: together.clone(),
            waiting: Arc::clone(&waiting),
            ..Ingestor::new(value)
        };
        nodes.push(metadata(start(ingestor).await));
    }
    let requests = ["a", "b", "c", "d"].map(|stream| RecentRowsRequest {
        stream: stream.to_owned(),
        ticket: "{}".to_owned(),
        whole_rows: None,
    });
    let answers = run_do_get_rpc_on_all(&nodes, &requests);
    let answers = tokio::time::timeout(Duration::from_secs(20), answers)
        .await
        .expect("one dataset was asked for after the other");
    let expected: Vec<_> = (0..FANOUT as i64 / 2).collect();
    for answer in answers.unwrap() {
        assert_eq!(values(&answer.batches), expected);
    }
    assert_eq!(*waiting.lock().unwrap(), (0, FANOUT));
}

/// Every dataset that lacks rows is named, with the ingestors at fault.
#[tokio::test]
async fn datasets_that_are_incomplete_are_named() {
    let answers = metadata(start(Ingestor::new(1)).await);
    let port = closed_port().await;
    let request = |stream: &str, ticket: &str| RecentRowsRequest {
        stream: stream.to_owned(),
        ticket: ticket.to_owned(),
        whole_rows: None,
    };
    let unreachable = |stream| {
        format!(
            "Recent rows of {stream} are incomplete: ingestor 127.0.0.1:{port} cannot be reached"
        )
    };
    let nodes = [answers, metadata(port)];
    let requests = [request("logs", "{}"), request("other", "{}")];
    let status = run_do_get_rpc_on_all(&nodes, &requests).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    let expected = [unreachable("logs"), unreachable("other")].join("; ");
    assert_eq!(status.message(), expected);
    // To try again does not help with this one.
    let requests = [request("other", "{}"), request("logs", "too much")];
    let status = run_do_get_rpc_on_all(&nodes, &requests).await.unwrap_err();
    assert_eq!(status.code(), Code::Internal);
    assert!(status.message().contains("logs") && status.message().contains("other"));
}

/// A port that refuses connections, as that of a stopped ingestor does.
async fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// The rows of a failed ingestor may be nowhere else, so the others' rows
/// must not pass for the whole answer.
#[tokio::test]
async fn ingestors_that_fail_are_named_instead_of_skipped() {
    let answers = start(Ingestor::new(1)).await;
    let stopped = [closed_port().await, closed_port().await];
    let mut nodes: Vec<_> = [stopped[0], answers, stopped[1]].map(metadata).into();
    nodes[0].domain_name = format!("http://admin:secret@127.0.0.1:{}/", stopped[0]);
    let token = nodes[0].token.clone();
    let status = rows_of(nodes, "logs", "{}", Some("{}")).await.unwrap_err();
    // The code that tells clients to try again.
    assert_eq!(status.code(), Code::Unavailable);
    assert_eq!(
        status.message(),
        format!(
            "Recent rows of logs are incomplete: ingestor 127.0.0.1:{} cannot be reached, \
             ingestor 127.0.0.1:{} cannot be reached",
            stopped[0], stopped[1]
        )
    );
    assert!(!format!("{status:?}").contains(&token));
}

/// An ingestor that stops takes its connections with it.
#[tokio::test]
async fn ingestors_that_hang_up_cannot_be_reached() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node = metadata(listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            client.read_exact(&mut [0; 24]).await.unwrap();
        }
    });
    let status = rows_of(vec![node], "logs", "{}", Some("{}"))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert!(status.message().ends_with("cannot be reached"), "{status}");
}

/// What an ingestor says when it fails is for the log. Its refusal of this
/// node's credentials must not read as a refusal of the client's.
#[tokio::test]
async fn refusals_of_an_ingestor_are_errors_of_the_cluster() {
    let refusals: [(fn(&[u8]) -> Option<Status>, Code, &str); 5] = [
        (
            |_| Some(Status::internal("private")),
            Code::Internal,
            "failed to answer",
        ),
        (
            |_| Some(Status::unknown("private")),
            Code::Internal,
            "failed to answer",
        ),
        (
            |_| Some(Status::unauthenticated("private")),
            Code::Internal,
            "refuses this node's credentials",
        ),
        (
            |_| Some(Status::unavailable("private")),
            Code::Unavailable,
            "is not available",
        ),
        (
            |_| Some(Status::resource_exhausted("private")),
            Code::Unavailable,
            "is overloaded",
        ),
    ];
    for (refuses, code, reason) in refusals {
        let port = start(Ingestor::refusing(refuses)).await;
        let status = rows_of(vec![metadata(port)], "logs", "{}", Some("{}"))
            .await
            .unwrap_err();
        assert_eq!(status.code(), code);
        assert_eq!(
            status.message(),
            format!("Recent rows of logs are incomplete: ingestor 127.0.0.1:{port} {reason}")
        );
    }
}

/// Ingestors learn of a stream with its first rows. Until then they refuse to
/// query it, or, when it was created through the querier, its columns.
#[tokio::test]
async fn ingestors_that_never_received_the_stream_have_no_rows() {
    let refuses: fn(&[u8]) -> Option<Status> = |_| Some(Status::internal("Failed to parse query"));
    let mut nodes = vec![metadata(start(Ingestor::new(1)).await)];
    for columns in [None, Some(Vec::new())] {
        let ingestor = Ingestor {
            columns,
            ..Ingestor::refusing(refuses)
        };
        nodes.push(metadata(start(ingestor).await));
    }
    for whole_rows in [None, Some("{}")] {
        let rows = rows_of(nodes.clone(), "logs", "{}", whole_rows).await;
        assert_eq!(values(&rows.unwrap()), [1]);
    }
}

/// Only an ingestor that refuses a query from the start may have no rows. One
/// whose answer breaks off had some, whatever it says about its schema.
#[tokio::test]
async fn ingestors_whose_answer_breaks_off_have_rows() {
    for columns in [None, Some(Vec::new())] {
        let ingestor = Ingestor {
            columns,
            breaks_off: true,
            ..Ingestor::new(1)
        };
        let port = start(ingestor).await;
        let status = rows_of(vec![metadata(port)], "logs", "{}", Some("{}"))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::Internal);
        assert!(status.message().ends_with("failed to answer"), "{status}");
    }
}

/// Resets the first request of a connection with an internal error, before
/// any answer, and says that it does not know the stream to the next one.
async fn start_resetting() -> u16 {
    const HEADERS: u8 = 1;
    const RST_STREAM: u8 = 3;
    const SETTINGS: u8 = 4;
    fn frame(kind: u8, flags: u8, stream: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0, 0, payload.len() as u8, kind, flags];
        frame.extend(stream);
        frame.extend(payload);
        frame
    }
    // `:status: 200`, then two headers spelled out: name, value.
    let mut unknown_stream = vec![0x88];
    for (name, value) in [("content-type", "application/grpc"), ("grpc-status", "9")] {
        unknown_stream.extend([0, name.len() as u8]);
        unknown_stream.extend(name.as_bytes());
        unknown_stream.push(value.len() as u8);
        unknown_stream.extend(value.as_bytes());
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        client.read_exact(&mut [0; 24]).await.unwrap();
        let settings = frame(SETTINGS, 0, [0; 4], &[]);
        client.write_all(&settings).await.unwrap();
        let mut requests = 0;
        let mut header = [0; 9];
        while client.read_exact(&mut header).await.is_ok() {
            let [a, b, c, kind, _, stream @ ..] = header;
            let mut payload = vec![0; u32::from_be_bytes([0, a, b, c]) as usize];
            client.read_exact(&mut payload).await.unwrap();
            if kind == HEADERS {
                requests += 1;
                let answer = match requests {
                    1 => frame(RST_STREAM, 0, stream, &[0, 0, 0, 2]),
                    // The end of the headers and of the answer.
                    _ => frame(HEADERS, 5, stream, &unknown_stream),
                };
                client.write_all(&answer).await.unwrap();
            }
        }
    });
    port
}

/// An error of the connection can have the code of a refusal.
#[tokio::test]
async fn ingestors_that_reset_a_query_did_not_refuse_it() {
    let node = metadata(start_resetting().await);
    let status = rows_of(vec![node], "logs", "{}", Some("{}"))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert!(status.message().ends_with("cannot be reached"), "{status}");
}

/// Leaving out an ingestor whose record cannot be read would leave out its
/// rows. Records hold credentials, which must not get out over that.
#[test]
fn ingestors_with_unreadable_records_fail_the_query() {
    crate::parseable::install_default_test_parseable();
    let node = metadata(8002);
    let current = serde_json::to_vec(&node).unwrap();
    // As nodes wrote it before they had types.
    let v3 = br#"{"version":"v3","port":"8000","domain_name":"http://10.0.0.7:8000/","bucket_name":"bucket","token":"Basic secret","ingestor_id":"old","flight_port":"9002"}"#;
    let records = [current.clone().into(), v3.as_slice().into()];
    let ingestors = read_ingestors("logs", &records).unwrap();
    assert_eq!(ingestors[0], node);
    assert_eq!(ingestors[1].domain_name, "http://10.0.0.7:8000/");
    assert_eq!(ingestors[1].flight_port, "9002");

    let token = r#"{"version":"v4","token":{"Basic":"secret"}}"#;
    for (record, reason) in [
        (token, "a field is missing or has another type"),
        (
            r#""Basic secret""#,
            "a field is missing or has another type",
        ),
        (&token[..30], "it is not JSON"),
        ("", "it is not JSON"),
    ] {
        let records = [current.clone().into(), record.to_owned().into()];
        let (status, log) = logged(|| read_ingestors("logs", &records).unwrap_err());
        assert_eq!(status.code(), Code::Internal);
        assert_eq!(
            status.message(),
            "Recent rows of logs are incomplete: the record of an ingestor cannot be read"
        );
        assert!(log.contains(reason), "{log}");
        assert!(log.contains(".parseable/ingestor.*.json"), "{log}");
        assert!(!log.contains("Basic") && !log.contains("secret"), "{log}");
    }
}

/// A path that is wrong must show, as certificates are refused over it.
#[test]
fn a_missing_directory_of_trusted_certificates_is_logged() {
    use crate::handlers::http::modal::ssl_acceptor::trusted_ca_certs;
    let certs = flight_test_certs::write();
    for (name, found) in [("ca", 1), ("missing", 0), ("node.pem", 0)] {
        let path = certs.path().join(name);
        let (trusted, log) = logged(|| trusted_ca_certs(Some(&path)).unwrap());
        assert_eq!(trusted.len(), found);
        let warned = log.contains("WARN") && log.contains(path.to_str().unwrap());
        assert_eq!(warned, found == 0, "{log}");
    }
    let (trusted, log) = logged(|| trusted_ca_certs(None).unwrap());
    assert!(trusted.is_empty() && log.is_empty(), "{log}");
}

/// The log has the request that removes a failed node, in the form that the
/// route takes for its scheme. It works, also without the slash at the end.
#[tokio::test]
async fn failed_ingestors_can_be_removed_as_the_log_says() {
    use crate::{handlers::http::cluster, parseable::PARSEABLE};
    use actix_web::{App, http::StatusCode, test, web};
    crate::parseable::install_default_test_parseable();
    let app = App::new().route(
        "/api/v1/cluster/{node_url}",
        web::delete().to(cluster::remove_node),
    );
    let app = test::init_service(app).await;
    for (registered, name, request) in [
        (
            "http://127.0.0.1:PORT/",
            "127.0.0.1:PORT",
            "127.0.0.1%3APORT",
        ),
        (
            "http://user:pass@127.0.0.1:PORT/",
            "127.0.0.1:PORT",
            "127.0.0.1%3APORT",
        ),
        ("http://[::1]:PORT/", "[::1]:PORT", "%5B%3A%3A1%5D%3APORT"),
        (
            "https://127.0.0.1:PORT/",
            "https://127.0.0.1:PORT/",
            "https%3A%2F%2F127.0.0.1%3APORT%2F",
        ),
        (
            "https://user:pass@127.0.0.1:PORT/",
            "https://127.0.0.1:PORT/",
            "https%3A%2F%2F127.0.0.1%3APORT%2F",
        ),
    ] {
        for slash in ["%2F", ""] {
            let port = closed_port().await;
            let with_port = |text: &str| text.replace("PORT", &port.to_string());
            let mut node = metadata(port);
            node.node_id = format!("removed{}", ulid::Ulid::new()).to_lowercase();
            node.domain_name = with_port(registered);
            PARSEABLE.metastore.put_node_metadata(&node).await.unwrap();

            let failure = Status::unavailable("private");
            let failed = [(node.clone(), failure)];
            let (status, log) = logged(|| super::ingestors_failed("logs", &failed));
            let name = with_port(name);
            assert!(
                status
                    .message()
                    .ends_with(&format!("ingestor {name} is not available"))
            );
            let request = with_port(request);
            assert!(
                log.contains(&format!("DELETE /api/v1/cluster/{request} on")),
                "{log}"
            );
            assert!(!log.contains("user") && !log.contains("pass"), "{log}");

            let request = match request.strip_suffix("%2F") {
                Some(request) => format!("{request}{slash}"),
                None => request,
            };
            let request = test::TestRequest::delete().uri(&format!("/api/v1/cluster/{request}"));
            let answer = test::call_service(&app, request.to_request()).await;
            assert_eq!(answer.status(), StatusCode::OK, "{registered}");
            let store = PARSEABLE.storage().get_object_store();
            let left = store.get_object(&node.file_path(), &None).await;
            assert!(left.is_err(), "{registered}");
        }
    }
}

/// What `run` returns, and what it logs.
fn logged<T>(run: impl FnOnce() -> T) -> (T, String) {
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend(text);
            Ok(text.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let result = tracing::subscriber::with_default(subscriber, run);
    let log = log.0.lock().unwrap().clone();
    (result, String::from_utf8(log).unwrap())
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
        let range = super::TimeRange::parse_query_time("10m", "now").unwrap();
        let plan = ctx.state().create_logical_plan(sql).await.unwrap();
        let asked_for = |ticket: String| {
            let ticket: serde_json::Value = serde_json::from_str(&ticket).unwrap();
            assert_eq!(
                (&ticket["startTime"], &ticket["endTime"]),
                (&"10m".into(), &"now".into())
            );
            // This one does not depend on the clock of the ingestor.
            let asked = Ticket::new(ticket.to_string());
            let staged = super::staged_rows_range(&asked).unwrap();
            assert_eq!((staged.start, staged.end), (range.start, range.end));
            ticket["query"].as_str().unwrap().to_owned()
        };
        let request = super::recent_rows_request(&query, &range, "logs", &plan, &schema, None);
        assert_eq!(request.stream, "logs");
        (asked_for(request.ticket), request.whole_rows.map(asked_for))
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
