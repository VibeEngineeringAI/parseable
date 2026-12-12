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

//! End-to-end checks that every server entry point (HTTP query, alerts,
//! tool executor, counts, dataset stats) applies the read-only SQL gate from
//! `parseable_query_core::read_only`: a statement that is not a read is
//! refused before a stream is loaded and before the catalog changes.

use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use parking_lot::RwLock;
use ulid::Ulid;

use crate::alerts::{alerts_utils::execute_alert_query, get_number_of_agg_exprs};
use crate::handlers::http::query::{
    Query, get_records_and_fields, get_records_and_fields_for_authorized_query, query_internal,
    stream_for_authorized_query,
};
use crate::parseable::{DEFAULT_TENANT, cold_load_attempted};
use crate::query::{QUERY_SESSION, resolve_stream_names, resolve_stream_names_for_tenant};
use crate::rbac::map::{
    EphemeralSession, ROLES, Roles, SESSIONS, SessionKey, Sessions, TEST_SERIAL, USER_GROUPS,
    USERS, UserGroups,
};
use crate::rbac::role::{Action, ParseableResourceType, Permission};
use crate::tool_executor::{bounded_tool_sql, validate_tool_sql};
use crate::utils::{time::TimeRange, user_auth_for_query};
use parseable_query_core::read_only::shapes::{READ_SHAPES, WRITE_SHAPES};

const START: &str = "2026-01-01T00:00:00Z";
const END: &str = "2026-01-01T01:00:00Z";

fn init() {
    crate::parseable::install_default_test_parseable();
    USERS.get_or_init(|| RwLock::new(crate::rbac::map::Users::default()));
    SESSIONS.get_or_init(|| RwLock::new(Sessions::default()));
    USER_GROUPS.get_or_init(|| RwLock::new(UserGroups::default()));
    ROLES.get_or_init(|| RwLock::new(Roles::default()));
}

/// A caller allowed to query every dataset, so a refusal below is the
/// read-only policy and not a missing grant.
fn reader_of_everything() -> SessionKey {
    SessionKey::Ephemeral(Arc::new(EphemeralSession {
        id: Ulid::new(),
        userid: format!("reader-{}", Ulid::new()).to_lowercase(),
        tenant: DEFAULT_TENANT.to_owned(),
        expires_at: Utc::now() + TimeDelta::minutes(5),
        permissions: vec![Permission::Resource(Action::Query, None)],
    }))
}

fn request(sql: &str) -> Query {
    Query {
        query: sql.to_owned(),
        start_time: START.to_owned(),
        end_time: END.to_owned(),
        send_null: false,
        fields: false,
        streaming: false,
        filter_tags: None,
    }
}

/// The catalog of the planner session every entry point plans against.
fn catalog() -> Arc<dyn datafusion::catalog::CatalogProvider> {
    QUERY_SESSION
        .get_ctx()
        .catalog("datafusion")
        .expect("default catalog")
}

fn schema_exists(schema: &str) -> bool {
    catalog().schema(schema).is_some()
}

/// A caller who may query only `stream`.
fn reader_of(stream: &str) -> SessionKey {
    SessionKey::Ephemeral(Arc::new(EphemeralSession {
        id: Ulid::new(),
        userid: format!("reader-{}", Ulid::new()).to_lowercase(),
        tenant: DEFAULT_TENANT.to_owned(),
        expires_at: Utc::now() + TimeDelta::minutes(5),
        permissions: vec![Permission::Resource(
            Action::Query,
            Some(ParseableResourceType::Stream(stream.to_owned())),
        )],
    }))
}

/// Every production path that plans or authorizes caller-supplied SQL.
async fn assert_refused_at_every_entry_point(sql: &str) {
    let key = reader_of_everything();
    let time_range = TimeRange::parse_human_time(START, END).unwrap();
    // HTTP `/query`, dataset stats and the tools' query path
    assert!(
        query_internal(request(sql), &key, &None).await.is_err(),
        "query_internal accepted: {sql}"
    );
    // counts SQL, dashboards, traces
    assert!(
        get_records_and_fields(&request(sql), &key, &None)
            .await
            .is_err(),
        "get_records_and_fields accepted: {sql}"
    );
    // PromQL and query context
    assert!(
        get_records_and_fields_for_authorized_query(&request(sql), &[], &None)
            .await
            .is_err(),
        "authorized query accepted: {sql}"
    );
    assert!(
        stream_for_authorized_query(&request(sql), &[], &None)
            .await
            .is_err(),
        "authorized stream accepted: {sql}"
    );
    // SQL alert creation and saved filters
    assert!(
        user_auth_for_query(&key, sql).await.is_err(),
        "user_auth_for_query accepted: {sql}"
    );
    assert!(
        resolve_stream_names(sql).is_err(),
        "resolve_stream_names accepted: {sql}"
    );
    assert!(
        resolve_stream_names_for_tenant(sql, &None).is_err(),
        "resolve_stream_names_for_tenant accepted: {sql}"
    );
    // SQL alert validation and evaluation
    assert!(
        get_number_of_agg_exprs(sql, &None).await.is_err(),
        "alert validation accepted: {sql}"
    );
    assert!(
        execute_alert_query(None, sql, &time_range, &None)
            .await
            .is_err(),
        "alert evaluation accepted: {sql}"
    );
    // the tool executor's `query_sql` and `explain_query`
    assert!(
        validate_tool_sql(sql).is_err(),
        "tool validator accepted: {sql}"
    );
    assert!(bounded_tool_sql(sql).is_err(), "tool SQL accepted: {sql}");
}

#[tokio::test]
async fn writes_are_refused_at_every_entry_point_before_any_load_or_catalog_change() {
    let _serial = TEST_SERIAL.lock().await;
    init();

    let id = Ulid::new().to_string().to_lowercase();
    let schema = format!("s{id}");
    let source = format!("src{id}");
    let statements = [
        format!("create schema \"{schema}\""),
        format!("create view \"{schema}\".v as select * from \"{source}\""),
        format!("create view v{id} as select * from \"{source}\""),
        format!("create table t{id} as select * from \"{source}\""),
        format!("explain create view v{id} as select * from \"{source}\""),
        format!("select * into t{id} from \"{source}\""),
        format!("with c as (select * into t{id} from \"{source}\") select * from c"),
        format!("insert into \"{source}\" values (1)"),
        format!("delete from \"{source}\""),
        format!("drop table \"{source}\""),
        format!("copy (select * from \"{source}\") to 'out-{id}.csv'"),
        format!("describe \"{source}\""),
        format!("select * from \"{source}\"; create schema \"{schema}\""),
        "set datafusion.execution.batch_size = 1".to_owned(),
    ];
    for sql in &statements {
        assert_refused_at_every_entry_point(sql).await;
    }
    // No entry point got as far as loading the stream a statement named,
    // and nothing was added to the shared catalog.
    assert!(!cold_load_attempted(&source));
    assert!(!schema_exists(&schema));
    for table in [format!("v{id}"), format!("t{id}")] {
        assert!(!QUERY_SESSION.get_ctx().table_exist(table.as_str()).unwrap());
    }
    // The assertions above look at the catalog the entry points share: a
    // write that does reach that session shows up in it.
    let control = format!("control{id}");
    assert!(!schema_exists(&control));
    QUERY_SESSION
        .get_ctx()
        .sql(&format!("create schema \"{control}\""))
        .await
        .unwrap();
    assert!(schema_exists(&control));
    let _ = catalog().deregister_schema(&control, true);
    assert!(!std::path::Path::new(&format!("out-{id}.csv")).exists());

    for sql in WRITE_SHAPES {
        assert_refused_at_every_entry_point(sql).await;
    }
}

#[tokio::test]
async fn denied_scoped_reader_is_refused_before_any_load() {
    let _serial = TEST_SERIAL.lock().await;
    init();
    let id = Ulid::new().to_string().to_lowercase();
    let granted = format!("granted{id}");
    let forbidden = format!("forbidden{id}");
    let key = reader_of(&granted);
    let time_range = TimeRange::parse_human_time(START, END).unwrap();

    for sql in [
        format!("select * from \"{forbidden}\""),
        format!("select count(*) from \"{forbidden}\""),
        format!("explain select * from \"{forbidden}\""),
        format!("with c as (select * from \"{forbidden}\") select count(*) from c"),
        format!("select 1 where exists (select 1 from \"{forbidden}\")"),
    ] {
        let error = query_internal(request(&sql), &key, &None)
            .await
            .err()
            .unwrap_or_else(|| panic!("query_internal served: {sql}"));
        assert!(
            error.to_string().contains("does not have access"),
            "{error}"
        );
        let error = get_records_and_fields(&request(&sql), &key, &None)
            .await
            .err()
            .unwrap_or_else(|| panic!("get_records_and_fields served: {sql}"));
        assert!(
            error.to_string().contains("does not have access"),
            "{error}"
        );
        assert!(user_auth_for_query(&key, &sql).await.is_err(), "{sql}");
        // A dataset the caller was not authorized for is not planned
        // either, whoever authorized the others.
        assert!(
            get_records_and_fields_for_authorized_query(
                &request(&sql),
                std::slice::from_ref(&granted),
                &None
            )
            .await
            .is_err(),
            "{sql}"
        );
        assert!(
            stream_for_authorized_query(&request(&sql), std::slice::from_ref(&granted), &None)
                .await
                .is_err(),
            "{sql}"
        );
    }
    // The forbidden stream was never loaded, and nothing was planned.
    assert!(!cold_load_attempted(&forbidden));
    assert!(
        !crate::parseable::PARSEABLE
            .streams
            .contains(&forbidden, &None)
    );

    // The reader's own stream is loaded for it (it does not exist here).
    let own = format!("select * from \"{granted}\"");
    assert!(query_internal(request(&own), &key, &None).await.is_err());
    assert!(cold_load_attempted(&granted));

    // A stored alert's query is confined the same way when it runs.
    let foreign = format!("select count(*) from other.\"{forbidden}\"");
    assert!(
        execute_alert_query(None, &foreign, &time_range, &None)
            .await
            .is_err()
    );
    assert!(!cold_load_attempted(&forbidden));
}

#[tokio::test]
async fn alert_sql_is_planned_by_the_query_session_and_must_be_a_plain_query() {
    let _serial = TEST_SERIAL.lock().await;
    init();
    let id = Ulid::new().to_string().to_lowercase();
    let stream = format!("alerts{id}");
    crate::parseable::PARSEABLE.get_or_create_stream(&stream, &None);
    let count = format!("select count(*) from \"{stream}\"");

    // The statement that was authorized is planned by the real session,
    // against Parseable's own catalog.
    let mut state = QUERY_SESSION.get_ctx().state();
    state.config_mut().options_mut().catalog.default_schema = "public".to_owned();
    let parsed = crate::query::ReadOnlySql::parse(&count).unwrap();
    assert_eq!(parsed.stream_names(), vec![stream.clone()]);
    let plan = parsed.into_logical_plan(&state).await;
    assert!(plan.is_ok(), "{:?}", plan.err());
    let aggregates = get_number_of_agg_exprs(&count, &None).await;
    assert!(
        aggregates.is_ok(),
        "{:?}",
        aggregates.err().map(|e| e.to_string())
    );

    // EXPLAIN is a read, and the query endpoints accept it ...
    let time_range = TimeRange::parse_human_time(START, END).unwrap();
    for explain in [
        format!("explain {count}"),
        format!("explain analyze {count}"),
    ] {
        assert!(crate::query::ReadOnlySql::parse(&explain).is_ok());
        // ... but an alert's query is not an EXPLAIN, at validation or
        // at evaluation.
        let error = get_number_of_agg_exprs(&explain, &None)
            .await
            .err()
            .unwrap_or_else(|| panic!("validation accepted: {explain}"));
        assert!(error.to_string().contains("plain query"), "{error}");
        let error = execute_alert_query(None, &explain, &time_range, &None)
            .await
            .err()
            .unwrap_or_else(|| panic!("evaluation accepted: {explain}"));
        assert!(error.to_string().contains("plain query"), "{error}");
    }
}

#[tokio::test]
async fn a_read_that_names_no_table_is_served_by_the_query_handler() {
    let _serial = TEST_SERIAL.lock().await;
    init();
    // No dataset is read, so no dataset grant is needed.
    let key = reader_of("some-other-stream");
    for (sql, expected) in [
        ("select 1 as one", serde_json::json!([{"one": 1}])),
        (
            "values (1), (2)",
            serde_json::json!([{"column1": 1}, {"column1": 2}]),
        ),
        (
            "SELECT * FROM (select 2 as two\n) AS \"__parseable_tool_result\" LIMIT 500",
            serde_json::json!([{"two": 2}]),
        ),
    ] {
        let response = query_internal(request(sql), &key, &None)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert!(response.status().is_success(), "{sql}");
        let body = actix_web::body::to_bytes(response.into_body())
            .await
            .unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows, expected, "{sql}");
    }

    // The streaming form of the same request.
    let mut streaming = request("select 1 as one");
    streaming.streaming = true;
    let response = query_internal(streaming, &key, &None)
        .await
        .unwrap_or_else(|error| panic!("streaming: {error}"));
    assert!(response.status().is_success());
    let body = actix_web::body::to_bytes(response.into_body())
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("\"one\":1"), "{body}");
}

#[tokio::test]
async fn reads_pass_the_shared_authorization_entry() {
    let _serial = TEST_SERIAL.lock().await;
    init();
    let key = reader_of_everything();
    for sql in READ_SHAPES {
        let result = user_auth_for_query(&key, sql).await;
        assert!(result.is_ok(), "rejected: {sql}: {:?}", result.err());
    }
}

#[tokio::test]
async fn generated_sql_is_read_only() {
    use crate::query::ReadOnlySql;
    use crate::storage::field_stats::build_stats_sql;

    // the tools' bounded query and its EXPLAIN form
    let bounded = bounded_tool_sql("select level, count(*) as c from logs group by level;")
        .expect("a plain select is a valid tool query");
    for sql in [bounded.clone(), format!("EXPLAIN {bounded}")] {
        let parsed = ReadOnlySql::parse(&sql);
        assert!(parsed.is_ok(), "rejected: {sql}: {:?}", parsed.err());
        assert_eq!(parsed.unwrap().stream_names(), vec!["logs"]);
    }
    // dataset statistics, with and without a field filter
    for sql in [
        build_stats_sql("logs", None, 0, 5),
        build_stats_sql(
            "logs",
            Some(&["level".to_owned(), "status".to_owned()]),
            10,
            5,
        ),
    ] {
        let parsed = ReadOnlySql::parse(&sql);
        assert!(parsed.is_ok(), "rejected: {sql}: {:?}", parsed.err());
    }
    // what Flight asks an ingestor for
    assert!(ReadOnlySql::parse("select * from \"my-stream\"").is_ok());
}
