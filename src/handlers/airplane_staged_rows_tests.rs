//! Every row counts once, whatever happens between the answer of an ingestor
//! and the moment a querier reads the manifests.
//!
//! One process is both nodes: [`Ingestor::answer`] goes through the Flight
//! service with the staging of the ingestor, and [`Ingestor::query`] runs with
//! what a querier has, that is the store, the answer and an empty staging.

use std::{collections::HashMap, path::Path, sync::mpsc};

use arrow_array::{Array, ArrayRef, Int64Array, RecordBatch, TimestampMillisecondArray};
use arrow_flight::decode::FlightRecordBatchStream;
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use chrono::{DateTime, TimeDelta, Utc};
use futures::TryStreamExt;
use serde_json::json;
use tempfile::TempDir;
use tonic::transport::Server;
use ulid::Ulid;

use super::{flight_auth_tests as auth, *};
use crate::{
    cli::Options,
    event::DEFAULT_TIMESTAMP_KEY,
    handlers::http::modal::NodeType,
    metadata::LogStreamMetadata,
    metastore::metadata_cache::METADATA_CACHE,
    parseable::Stream,
    query::staged_rows::StagedCoverage,
    rbac::{
        map::{TEST_SERIAL, mut_roles, mut_users},
        role::model::{DefaultPrivilege, Role},
        user::User,
    },
    storage::{ObjectStoreFormat, StreamType},
};

struct Answer {
    rows: Vec<RecordBatch>,
    coverage: Option<StagedCoverage>,
}

struct Ingestor {
    name: String,
    stream: Arc<Stream>,
    staging: TempDir,
    format: ObjectStoreFormat,
    /// The ids of the rows that were pushed are the numbers below this.
    rows: i64,
    range: (DateTime<Utc>, DateTime<Utc>),
    /// For the custom partition, if there is one.
    city: &'static str,
}

fn schema() -> Arc<Schema> {
    let timestamp = DataType::Timestamp(TimeUnit::Millisecond, None);
    Arc::new(Schema::new(vec![
        Field::new(DEFAULT_TIMESTAMP_KEY, timestamp.clone(), false),
        Field::new("event_time", timestamp, true),
        Field::new("id", DataType::Int64, true),
        Field::new("unused", DataType::Int64, true),
    ]))
}

fn new_stream(name: &str, staging: &Path, format: &ObjectStoreFormat) -> Arc<Stream> {
    // The service does it before an answer, for the directory of the process.
    file_numbers::keep_reserved(staging).unwrap();
    let options = Options {
        local_staging_path: staging.to_path_buf(),
        row_group_size: 262_144,
        ..Options::default()
    };
    let metadata = LogStreamMetadata {
        time_partition: format.time_partition.clone(),
        custom_partition: format.custom_partition.clone(),
        ..LogStreamMetadata::default()
    };
    let stream = Stream::new(Arc::new(options), name, metadata, None, &None);
    let mut metadata = stream.metadata.write().unwrap();
    for field in schema().fields() {
        let name = field.name().clone();
        metadata.schema_mut().insert(name, field.clone());
    }
    drop(metadata);
    stream
}

fn register(stream: &Arc<Stream>) {
    let mut streams = PARSEABLE.streams.write().unwrap();
    let streams = streams.entry(DEFAULT_TENANT.to_owned()).or_default();
    streams.insert(stream.stream_name.clone(), stream.clone());
}

impl Ingestor {
    async fn new() -> Self {
        Self::with(ObjectStoreFormat::default()).await
    }

    async fn with(format: ObjectStoreFormat) -> Self {
        auth::init_auth_maps();
        let name = format!("staged-{}", Ulid::new()).to_lowercase();
        let metastore = &PARSEABLE.metastore;
        let schema = schema().as_ref().clone();
        metastore.put_schema(schema, &name, &None).await.unwrap();
        metastore
            .put_stream_json(&format, &name, &None)
            .await
            .unwrap();
        let staging = tempfile::tempdir().unwrap();
        let stream = new_stream(&name, staging.path(), &format);
        register(&stream);
        let now = Utc::now();
        Self {
            name,
            stream,
            staging,
            format,
            rows: 0,
            range: (now - TimeDelta::minutes(30), now + TimeDelta::minutes(5)),
            city: "a b",
        }
    }

    /// Ingests ten rows.
    fn push(&mut self) {
        let ids = self.rows..self.rows + 10;
        self.rows = ids.end;
        let now = Utc::now();
        let event_time = now - TimeDelta::minutes(7);
        let times = |time: DateTime<Utc>| -> ArrayRef {
            Arc::new(TimestampMillisecondArray::from(vec![
                time.timestamp_millis();
                10
            ]))
        };
        let ids: ArrayRef = Arc::new(Int64Array::from_iter_values(ids));
        let columns = vec![times(now), times(event_time), ids.clone(), ids];
        let batch = RecordBatch::try_new(schema(), columns).unwrap();
        let partition = self.format.custom_partition.iter();
        let partition: HashMap<_, _> = partition
            .map(|field| (field.clone(), self.city.to_owned()))
            .collect();
        let time = match self.format.time_partition {
            Some(_) => event_time,
            None => now,
        };
        self.stream
            .push(
                "key",
                &batch,
                time.naive_utc(),
                &partition,
                StreamType::UserDefined,
            )
            .unwrap();
    }

    /// Converts all rows that are not Parquet yet.
    fn convert(&self) {
        self.stream.flush_and_convert(false, true, &None).unwrap();
    }

    /// Uploads and commits all Parquet files, and removes them from staging.
    async fn upload(&self) {
        let store = PARSEABLE.storage().get_object_store();
        let uploaded = store.upload_files_from_staging(&self.name, None).await;
        uploaded.unwrap();
        assert!(self.stream.parquet_files().is_empty());
    }

    /// Uploads the only Parquet file in staging and stops before the commit.
    /// Without a manifest, queries list the store.
    fn upload_uncommitted(&self) {
        let [staged] = &self.stream.parquet_files()[..] else {
            panic!("expected one file");
        };
        let key = crate::storage::object_storage::stream_relative_path(
            &self.name,
            staged.file_name().unwrap().to_str().unwrap(),
            &self.format.custom_partition,
            &None,
        );
        let store = PARSEABLE.storage().get_object_store();
        let path = store.absolute_url(relative_path::RelativePath::new(&key));
        let path = Path::new("/").join(path.to_string());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::copy(staged, path).unwrap();
    }

    /// Starts again on the same staging directory. The rows are recovered by
    /// the caller.
    fn restart(&mut self) {
        file_numbers::forget(self.staging.path());
        self.stream = new_stream(&self.name, self.staging.path(), &self.format);
        register(&self.stream);
    }

    fn ticket(&self, sql: &str) -> serde_json::Value {
        let (start, end) = self.range;
        json!({"query": sql, "startTime": start.to_rfc3339(), "endTime": end.to_rfc3339()})
    }

    /// What this ingestor tells a querier.
    async fn answer(&self) -> Answer {
        let columns = r#""p_timestamp", "event_time", "id""#;
        let mut ticket = self.ticket(&format!("select {columns} from \"{}\"", self.name));
        ticket["stagedRows"] = json!([self.range.0, self.range.1]);
        ask(ticket).await.unwrap()
    }

    /// The ids that `condition` selects, and their number, for a querier that
    /// got `answer`.
    async fn query_where(&self, answer: &Answer, condition: &str) -> (Vec<i64>, i64) {
        let elsewhere = tempfile::tempdir().unwrap();
        let querier = new_stream(&self.name, elsewhere.path(), &self.format);
        register(&querier);
        let mut results = Vec::new();
        for columns in ["id", "count(*)"] {
            let sql = format!("select {columns} from \"{}\" {condition}", self.name);
            let batch = prepare_temporary_batch(&self.name, answer.rows.iter().collect()).unwrap();
            let covered = CoveredFiles::new(answer.coverage.clone());
            let mut staging = RequestScopedStaging::default();
            staging.receive(self.name.clone(), None, batch, covered);

            let state = QUERY_SESSION.get_ctx().state();
            let query = serde_json::from_value(self.ticket(&sql)).unwrap();
            let range = TimeRange::new(self.range.0, self.range.1);
            let sql = ReadOnlySql::parse(&sql).unwrap();
            let query = into_query(&query, sql, &state, range).await.unwrap();
            let staging = Some(Arc::new(staging));
            let result = execute_with_temporary_staging(query, false, &None, staging).await;
            let (actix_web::Either::Left(batches), _) = result.unwrap() else {
                panic!("expected batches");
            };
            results.push(int64s(&batches));
        }
        register(&self.stream);
        let mut ids = results.remove(0);
        ids.sort_unstable();
        (ids, results[0][0])
    }

    /// Requires a query to see the first `rows` rows, each of them once.
    #[track_caller]
    fn expect(&self, answer: &Answer, rows: i64) -> impl Future<Output = ()> {
        let caller = std::panic::Location::caller();
        async move {
            let expected: Vec<_> = (0..rows).collect();
            let result = self.query_where(answer, "").await;
            assert_eq!(result, (expected, rows), "at {caller}");
        }
    }
}

impl Drop for Ingestor {
    fn drop(&mut self) {
        PARSEABLE.streams.delete(&self.name, &None);
    }
}

fn int64s(batches: &[RecordBatch]) -> Vec<i64> {
    let columns = batches.iter().map(|batch| {
        let name = batch
            .schema()
            .fields()
            .iter()
            .position(|f| f.name() == "id");
        let column = batch.column(name.unwrap_or(0));
        column.as_any().downcast_ref::<Int64Array>().unwrap()
    });
    columns
        .flat_map(|column| column.values().to_vec())
        .collect()
}

async fn ask(ticket: serde_json::Value) -> Result<Answer, Status> {
    let _serial = TEST_SERIAL.lock().await;
    auth::init_auth_maps();
    let session = auth::create_session_with_privilege(None, DefaultPrivilege::Admin);
    let ticket = Ticket::new(ticket.to_string());
    let answer = AirServiceImpl {}
        .do_get(auth::session_cookie_request(ticket, session))
        .await?;
    let answer = answer.into_inner().map_err(Into::into);
    let mut answer = FlightRecordBatchStream::new_from_flight_data(answer);
    let rows = (&mut answer).try_collect().await.unwrap();
    let schema = answer.schema().cloned();
    Ok(Answer {
        rows,
        coverage: schema.and_then(|schema| StagedCoverage::of_answer(&schema).unwrap()),
    })
}

#[tokio::test]
async fn rows_count_once_wherever_they_are_when_the_manifests_are_read() {
    let mut node = Ingestor::new().await;
    // In the store before the answer: not in it.
    node.push();
    node.convert();
    node.upload().await;
    let uploaded = node.answer().await;
    assert!(uploaded.rows.iter().all(|batch| batch.num_rows() == 0));
    node.expect(&uploaded, 10).await;
    // Parquet in staging, and rows that are not Parquet yet.
    node.push();
    node.convert();
    node.push();
    let answer = node.answer().await;
    assert_eq!(int64s(&answer.rows).len(), 20);
    assert_eq!(answer.coverage.as_ref().unwrap().files.len(), 1);
    node.expect(&answer, 30).await;
    // Both get to the store after the answer, with rows that are newer.
    node.push();
    node.convert();
    node.expect(&answer, 30).await;
    node.upload().await;
    node.expect(&answer, 30).await;
    // An answer after that has none of them, and one before has only its own.
    let later = node.answer().await;
    assert!(later.coverage.is_some());
    node.expect(&later, 40).await;
    node.expect(&uploaded, 10).await;
    // The files that are left out are the newest, where a limit looks first.
    let (some, _) = node.query_where(&uploaded, "limit 5").await;
    assert_eq!(some.len(), 5);
}

/// Files that are uploaded while the ingestor still has them in staging, as
/// for the time that their commit or their removal takes.
#[tokio::test]
async fn files_that_are_uploaded_but_still_staged_count_once() {
    for committed in [false, true] {
        let mut node = Ingestor::new().await;
        node.push();
        node.convert();
        let staged = node.stream.parquet_files().remove(0);
        let kept = node.staging.path().join("kept");
        std::fs::hard_link(&staged, &kept).unwrap();
        if committed {
            node.upload().await;
            std::fs::hard_link(&kept, &staged).unwrap();
        } else {
            node.upload_uncommitted();
            // It is there to be found.
            let nothing = Answer {
                rows: vec![],
                coverage: None,
            };
            node.expect(&nothing, 10).await;
            // Also if it is older, and its day is not known to this node yet.
            METADATA_CACHE.invalidate_stream(&node.name, &None);
            let dates = METADATA_CACHE.stream_dates(&node.name, &None, || async {
                Ok::<_, std::convert::Infallible>(vec![])
            });
            dates.await.unwrap();
            let other = Answer {
                rows: vec![],
                coverage: Some(StagedCoverage {
                    files: vec![],
                    last: file_numbers::FileNumber::of(Ulid::new()),
                }),
            };
            node.expect(&other, 10).await;
        }
        let answer = node.answer().await;
        assert_eq!(int64s(&answer.rows).len(), 10);
        node.expect(&answer, 10).await;
    }
}

#[tokio::test]
async fn conversions_under_way_during_the_answer_count_once() {
    let mut node = Ingestor::new().await;
    node.push();
    let (reached, at_publication) = mpsc::channel();
    let (go_on, may_publish) = mpsc::channel::<()>();
    let may_publish = std::sync::Mutex::new(may_publish);
    node.stream.before_publication(move || {
        reached.send(()).unwrap();
        let _ = may_publish.lock().unwrap().recv();
    });
    let stream = node.stream.clone();
    let conversion =
        std::thread::spawn(move || stream.flush_and_convert(false, true, &None).unwrap());
    let limit = std::time::Duration::from_secs(30);
    at_publication.recv_timeout(limit).unwrap();
    // The file has its number and no reader finds it yet.
    let answer = node.answer().await;
    assert_eq!(int64s(&answer.rows).len(), 10);
    drop(go_on);
    conversion.join().unwrap();
    node.expect(&answer, 10).await;
    node.upload().await;
    node.expect(&answer, 10).await;
    let later = node.answer().await;
    assert!(later.coverage.as_ref().unwrap().files.is_empty());
    node.expect(&later, 10).await;
}

/// The file of a conversion that is cut off after its journal is written keeps
/// its name, also in the next run of the process.
#[tokio::test]
async fn rows_count_once_across_a_restart_in_the_middle_of_a_conversion() {
    let mut node = Ingestor::new().await;
    node.push();
    node.stream.before_publication(|| panic!("cut off"));
    let converted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| node.convert()));
    assert!(converted.is_err());
    // The same run still has the rows, and names the file.
    let before = node.answer().await;
    assert_eq!(int64s(&before.rows).len(), 10);
    assert_eq!(before.coverage.as_ref().unwrap().files.len(), 1);

    node.restart();
    // The next one answers when it has them again.
    assert!(node.stream.has_leftover_rows());
    node.stream.flush_and_convert(true, false, &None).unwrap();
    let after = node.answer().await;
    assert_eq!(int64s(&after.rows).len(), 10);
    node.upload().await;
    node.expect(&before, 10).await;
    node.expect(&after, 10).await;
}

#[tokio::test]
async fn rows_count_once_across_a_restart_before_their_conversion() {
    let mut node = Ingestor::new().await;
    node.push();
    node.stream.flush(true).unwrap();
    let before = node.answer().await;
    node.restart();
    node.stream.flush_and_convert(true, false, &None).unwrap();
    // Recovered rows are staged rows again.
    let recovered = node.answer().await;
    assert_eq!(int64s(&recovered.rows).len(), 10);
    node.push();
    node.convert();
    node.upload().await;
    node.expect(&before, 10).await;
    node.expect(&recovered, 10).await;
    node.expect(&node.answer().await, 20).await;
}

/// An answer without rows that are in staging would say that the files they get
/// into are covered. So there is none until this run reads them.
#[tokio::test]
async fn rows_from_before_a_restart_are_waited_for() {
    for unfinished in [false, true] {
        let mut node = Ingestor::new().await;
        assert!(!node.stream.has_leftover_rows());
        node.push();
        node.stream.flush(true).unwrap();
        if unfinished {
            for file in node.stream.arrow_files() {
                std::fs::rename(&file, file.with_extension("arrows.part")).unwrap();
            }
        }
        node.restart();
        // The rows that the new run gets do not change that.
        node.push();
        for sql in ["select id from", "select no_such_column from"] {
            let mut ticket = node.ticket(&format!("{sql} \"{}\"", node.name));
            ticket["stagedRows"] = json!([node.range.0, node.range.1]);
            let refused = ask(ticket).await.err().unwrap();
            assert_eq!(refused.code(), tonic::Code::Unavailable);
            assert!(refused.message().contains(&node.name));
        }
        let schema = Arc::new(schema().as_ref().clone());
        assert!(node.stream.capture_staged_rows(&schema, |_| ()).is_err());
        // The periodic sync does it for a stream that was not there at start,
        // or that the startup sync failed for.
        node.stream.flush_and_convert(false, false, &None).unwrap();
        let answer = node.answer().await;
        node.expect(&answer, 20).await;
        node.convert();
        node.upload().await;
        node.expect(&answer, 20).await;
        node.expect(&node.answer().await, 20).await;
    }
}

/// A dataset can be loaded after the answer was not refused at first. A
/// querier takes other errors for no rows, if the dataset has no columns yet.
#[tokio::test]
async fn rows_that_are_left_after_the_first_look_are_waited_for() {
    // Found when the rows are captured, and when the query cannot be planned.
    for column in ["id", "no_such_column"] {
        let mut node = Ingestor::new().await;
        node.push();
        node.stream.leave_rows_after_first_look();
        let mut ticket = node.ticket(&format!("select {column} from \"{}\"", node.name));
        ticket["stagedRows"] = json!([node.range.0, node.range.1]);
        let refused = ask(ticket).await.err().unwrap();
        assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused}");
        let expected = StagingError::LeftoverRows(node.name.clone()).to_string();
        assert_eq!(refused.message(), expected);
    }
}

/// The shutdown sync converts all rows, whatever was left before.
#[tokio::test]
async fn shutdown_converts_leftover_rows() {
    let mut node = Ingestor::new().await;
    for _ in 0..2 {
        node.push();
        node.stream.flush(true).unwrap();
    }
    let left = node.stream.data_path.join("processing_1");
    std::fs::create_dir(&left).unwrap();
    let interrupted = node.stream.arrow_files().remove(0);
    std::fs::rename(&interrupted, left.join(interrupted.file_name().unwrap())).unwrap();
    node.restart();
    node.push();
    assert!(node.stream.has_leftover_rows());
    node.convert();
    assert!(node.stream.arrow_files().is_empty());
    assert!(node.stream.inprocess_arrow_files().is_empty());
    node.restart();
    assert!(!node.stream.has_leftover_rows());
    node.upload().await;
    node.expect(&node.answer().await, 30).await;
}

/// Something that cannot be listed may have rows, until it can be.
#[tokio::test]
async fn directories_that_cannot_be_listed_are_waited_for() {
    let unlisted = |path: &Path| std::os::unix::fs::symlink(path, path).unwrap();
    for interrupted in [false, true] {
        let mut node = Ingestor::new().await;
        node.push();
        node.stream.flush(true).unwrap();
        let data_path = node.stream.data_path.clone();
        let elsewhere = node.staging.path().join("elsewhere");
        let hidden = match interrupted {
            true => {
                let left = data_path.join("processing_1");
                std::fs::create_dir(&left).unwrap();
                for file in node.stream.arrow_files() {
                    std::fs::rename(&file, left.join(file.file_name().unwrap())).unwrap();
                }
                left
            }
            false => data_path,
        };
        std::fs::rename(&hidden, &elsewhere).unwrap();
        unlisted(&hidden);
        node.restart();
        assert!(node.stream.has_leftover_rows());
        // One more try does not help, and does not change that.
        let _ = node.stream.recover_leftover_rows(&None);
        let mut ticket = node.ticket(&format!("select id from \"{}\"", node.name));
        ticket["stagedRows"] = json!([node.range.0, node.range.1]);
        let refused = ask(ticket).await.err().unwrap();
        assert_eq!(refused.code(), tonic::Code::Unavailable);

        std::fs::remove_file(&hidden).unwrap();
        std::fs::rename(&elsewhere, &hidden).unwrap();
        node.stream.recover_leftover_rows(&None).unwrap();
        let answer = node.answer().await;
        assert_eq!(int64s(&answer.rows).len(), 10);
        node.convert();
        node.upload().await;
        node.expect(&answer, 10).await;
    }
}

/// A file that cannot be recovered at first may be later. Its rows stay out of
/// the answers until it is uploaded, as earlier answers did not have them.
#[tokio::test]
async fn rows_that_are_recovered_late_are_read_from_the_store() {
    let mut node = Ingestor::new().await;
    node.push();
    node.stream.flush(true).unwrap();
    let file = node.stream.arrow_files().remove(0);
    let elsewhere = node.staging.path().join("elsewhere");
    std::fs::rename(&file, &elsewhere).unwrap();
    node.restart();
    let before = node.answer().await;
    std::fs::rename(&elsewhere, file.with_extension("arrows.part")).unwrap();
    node.stream.flush_and_convert(true, false, &None).unwrap();
    let after = node.answer().await;
    node.convert();
    node.upload().await;
    node.expect(&before, 10).await;
    node.expect(&after, 10).await;
}

/// Without memory staging, queries do not see rows before they are Parquet.
/// So the files made after an answer have rows that it lacks, whatever run
/// makes them.
#[tokio::test]
async fn rows_count_once_without_memory_staging() {
    for restart in [false, true] {
        let mut node = Ingestor::new().await;
        let no_memory = |node: &Ingestor| node.stream.writer.lock().unwrap().mem = None;
        no_memory(&node);
        node.push();
        node.convert();
        node.push();
        node.stream.flush(true).unwrap();
        let answer = node.answer().await;
        assert_eq!(int64s(&answer.rows).len(), 10);
        if restart {
            node.restart();
            no_memory(&node);
        }
        node.stream.flush_and_convert(true, false, &None).unwrap();
        node.convert();
        node.expect(&answer, 10).await;
        node.upload().await;
        node.expect(&answer, 20).await;
        node.expect(&node.answer().await, 20).await;
    }
}

/// Manifests and listings do not spell all values as the files in staging.
#[tokio::test]
async fn partition_values_that_stores_encode_count_once() {
    for city in ["München", "São Paulo", "50%", "50%25", "tag#1", "a~b"] {
        for committed in [false, true] {
            let mut node = Ingestor::with(ObjectStoreFormat {
                custom_partition: Some("city".to_owned()),
                ..ObjectStoreFormat::default()
            })
            .await;
            node.city = city;
            node.push();
            node.convert();
            let answer = node.answer().await;
            assert_eq!(answer.coverage.as_ref().unwrap().files.len(), 1);
            match committed {
                true => node.upload().await,
                false => node.upload_uncommitted(),
            }
            node.expect(&answer, 10).await;
        }
    }
}

/// A crash can leave rows in a processing directory.
#[tokio::test]
async fn rows_left_by_an_interrupted_conversion_are_waited_for() {
    let mut node = Ingestor::new().await;
    node.push();
    node.stream.flush(true).unwrap();
    let before = node.answer().await;
    let left = node.stream.data_path.join("processing_1");
    std::fs::create_dir(&left).unwrap();
    for file in node.stream.arrow_files() {
        std::fs::rename(&file, left.join(file.file_name().unwrap())).unwrap();
    }
    node.restart();
    assert!(node.stream.has_leftover_rows());
    node.stream.recover_leftover_rows(&None).unwrap();
    let after = node.answer().await;
    assert_eq!(int64s(&after.rows).len(), 10);
    node.stream.flush_and_convert(true, false, &None).unwrap();
    node.expect(&after, 10).await;
    node.upload().await;
    node.expect(&before, 10).await;
    node.expect(&after, 10).await;
}

#[tokio::test]
async fn partitioned_datasets_count_every_row_once() {
    for (time, custom) in [(true, false), (false, true), (true, true)] {
        let mut node = Ingestor::with(ObjectStoreFormat {
            time_partition: time.then(|| "event_time".to_owned()),
            custom_partition: custom.then(|| "city".to_owned()),
            ..ObjectStoreFormat::default()
        })
        .await;
        node.push();
        node.convert();
        node.upload().await;
        node.push();
        node.convert();
        node.push();
        let answer = node.answer().await;
        assert_eq!(int64s(&answer.rows).len(), 20);
        node.expect(&answer, 30).await;
        node.convert();
        node.upload().await;
        node.expect(&answer, 30).await;
    }
}

/// The range can be older than what is still in staging, by the clock of any
/// of the nodes or as a query says so itself. The ingestor answers for all of
/// its staged rows, so nothing in the store may be missed or come from a cache.
#[tokio::test]
async fn ranges_before_the_staging_window_count_every_row_once() {
    let mut node = Ingestor::with(ObjectStoreFormat {
        time_partition: Some("event_time".to_owned()),
        ..ObjectStoreFormat::default()
    })
    .await;
    let old = format!(
        "where event_time < '{}'",
        (Utc::now() - TimeDelta::minutes(6)).format("%Y-%m-%dT%H:%M:%S")
    );
    node.push();
    node.convert();
    node.upload().await;
    let first = node.answer().await;
    assert_eq!(node.query_where(&first, &old).await.1, 10);
    node.push();
    node.convert();
    let answer = node.answer().await;
    assert_eq!(node.query_where(&answer, &old).await.1, 20);
    node.upload().await;
    assert_eq!(node.query_where(&answer, &old).await.1, 20);

    // Committed before the answer, and unknown to what this querier cached.
    node.push();
    node.convert();
    let (metastore, name) = (&PARSEABLE.metastore, &node.name);
    let format = metastore.get_stream_json(name, false, &None, false).await;
    let format: ObjectStoreFormat = serde_json::from_slice(&format.unwrap()).unwrap();
    let item = format.snapshot.manifest_list[0].clone();
    let (lower, upper, path) = (
        item.time_lower_bound,
        item.time_upper_bound,
        item.manifest_path,
    );
    let stale = metastore.get_manifest(name, lower, upper, Some(path.clone()), &None);
    let stale = stale.await.unwrap();
    assert_eq!(stale.as_ref().unwrap().files.len(), 2);
    node.upload().await;
    let answer = node.answer().await;
    assert!(int64s(&answer.rows).is_empty());
    METADATA_CACHE.invalidate_stream(&node.name, &None);
    let stale = METADATA_CACHE.manifest(&node.name, &None, &path, || async {
        Ok::<_, std::convert::Infallible>(stale)
    });
    stale.await.unwrap();
    assert_eq!(node.query_where(&answer, &old).await.1, 30);

    node.push();
    node.range.1 = Utc::now() - TimeDelta::minutes(6);
    let answer = node.answer().await;
    assert_eq!(int64s(&answer.rows).len(), 10);
}

/// A querier of an older version asks without the marker, and gets what it
/// always got: everything, in an answer that promises nothing.
#[tokio::test]
async fn queriers_that_do_not_ask_for_staged_rows_get_all_rows() {
    let mut node = Ingestor::new().await;
    node.push();
    node.convert();
    node.upload().await;
    node.push();
    let ticket = node.ticket(&format!("select * from \"{}\"", node.name));
    let answer = ask(ticket).await.unwrap();
    assert!(answer.coverage.is_none());
    let mut ids = int64s(&answer.rows);
    ids.sort_unstable();
    assert_eq!(ids, (0..20).collect::<Vec<_>>());
    // As before, a querier has those in the store twice then.
    assert_eq!(node.query_where(&answer, "").await.1, 30);
}

#[tokio::test]
async fn staged_rows_are_not_promised_for_more_than_one_scan() {
    let node = Ingestor::new().await;
    let name = &node.name;
    let mut ticket = node.ticket(&format!(
        "select a.id from \"{name}\" a join \"{name}\" b on a.id = b.id"
    ));
    ticket["stagedRows"] = json!([node.range.0, node.range.1]);
    let refused = ask(ticket).await.err().unwrap();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
}

/// An ingestor that listens, and its record as of a registered one.
async fn listening() -> IngestorMetadata {
    let (mut user, password) = User::new_basic("staged-rows".to_owned(), None, false);
    let role = "staged-rows-role".to_owned();
    let privileges = vec![DefaultPrivilege::Admin];
    mut_roles()
        .entry(DEFAULT_TENANT.to_owned())
        .or_default()
        .insert(role.clone(), Role::create_user_role(privileges));
    user.roles.insert(role);
    mut_users().insert(user);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = futures::stream::unfold(listener, |listener| async {
        let socket = listener.accept().await.map(|(socket, _)| socket);
        Some((socket, listener))
    });
    let server = Server::builder().add_service(FlightServiceServer::new(AirServiceImpl {}));
    tokio::spawn(server.serve_with_incoming(incoming));
    IngestorMetadata::new(
        "0".into(),
        format!("http://127.0.0.1:{port}/"),
        "bucket".into(),
        "staged-rows",
        &password,
        "node".into(),
        port.to_string(),
        None,
        NodeType::Ingestor,
    )
}

/// The rows of each dataset are in one of the places that a row can be in, so
/// a dataset that is not asked for, or whose files are read too, shows.
#[tokio::test]
async fn queries_over_several_datasets_count_every_row_once() {
    let _serial = TEST_SERIAL.lock().await;
    auth::init_auth_maps();
    let node = [listening().await];
    let mut datasets = [Ingestor::new().await, Ingestor::new().await];
    for dataset in &mut datasets {
        dataset.push();
        dataset.convert();
        dataset.upload().await;
        dataset.push();
        dataset.convert();
        dataset.push();
    }
    // `b` has ten rows more.
    datasets[1].push();
    for (sql, asked, expected) in [
        ("select count(*) from {a}", 1, 30),
        ("select count(*) from {a}, {b}", 2, 1200),
        (
            "select count(*) from {a} x join {b} y on x.id = y.id",
            2,
            30,
        ),
        (
            "select count(*) from {b} x join {b} y on x.id = y.id",
            1,
            40,
        ),
        (
            "with r as (select id from {b}) select count(*) from r left join {a} on r.id = {a}.id",
            2,
            40,
        ),
        // The name of a dataset, for something else.
        (
            "with {a} as (select id from {b}) select count(*) from {a}",
            1,
            40,
        ),
        (
            "select count(*) from {b} where id not in (select id from {a})",
            2,
            10,
        ),
        (
            "select count(*) from {b} where not exists (select 1 from {a} where {a}.id = {b}.id)",
            2,
            10,
        ),
        (
            "select count(*) from {b} o where 1 = (select count(*) from {a} i where i.id = o.id)",
            2,
            30,
        ),
        (
            "select count(*) from (select id from {a} union all select id from {b})",
            2,
            70,
        ),
        (
            "select count(*) from (select id from {a} union select id from {b})",
            2,
            40,
        ),
        (
            "select count(*) from {b} where id < (select count(*) from {a})",
            2,
            30,
        ),
    ] {
        let mut sql = sql.to_owned();
        for (name, dataset) in ["{a}", "{b}"].iter().zip(&datasets) {
            sql = sql.replace(name, &format!("\"{}\"", dataset.name));
        }
        let state = QUERY_SESSION.get_ctx().state();
        let ticket = serde_json::from_value(datasets[0].ticket(&sql)).unwrap();
        let parsed = ReadOnlySql::parse(&sql).unwrap();
        let names = parsed.stream_names_for_tenant(&None).unwrap();
        assert_eq!(names.len(), asked, "{sql}");
        let (start, end) = datasets[0].range;
        let query = into_query(&ticket, parsed, &state, TimeRange::new(start, end));
        let query = query.await.unwrap();
        let staging = rows_of_ingestors(&node, &ticket, &query, &names).await;
        let staging = Some(Arc::new(staging.unwrap()));

        let elsewhere = tempfile::tempdir().unwrap();
        for Ingestor { name, format, .. } in &datasets {
            register(&new_stream(name, elsewhere.path(), format));
        }
        let result = execute_with_temporary_staging(query, false, &None, staging).await;
        let (actix_web::Either::Left(batches), _) = result.unwrap() else {
            panic!("expected batches");
        };
        for dataset in &datasets {
            register(&dataset.stream);
        }
        assert_eq!(int64s(&batches), [expected], "{sql}");
    }
}
