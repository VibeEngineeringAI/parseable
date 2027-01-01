// SPDX-License-Identifier: AGPL-3.0-or-later
//! Community PromQL HTTP API over existing OTLP metric datasets.

mod histogram;
mod profile;
use profile::Profile;
#[cfg(unix)]
mod worker_io;
#[cfg(unix)]
use worker_io::rank_workers;
mod cache;

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hasher;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use actix_web::{HttpRequest, HttpResponse, ResponseError, Scope, http::StatusCode, web};
use arrow::buffer::{Buffer, NullBuffer, ScalarBuffer};
use arrow_array::{
    Array, ArrayRef, BinaryViewArray, BooleanArray, Float16Array, Float32Array, Float64Array,
    GenericByteViewArray, Int8Array, Int16Array, Int32Array, Int64Array, LargeStringArray,
    RecordBatch, RecordBatchOptions, StringArray, StringViewArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array, timezone::Tz, types::ByteViewType,
};
use arrow_json::writer::{EncoderOptions, NullableEncoder, make_encoder};
use arrow_schema::{DataType, FieldRef, TimeUnit};
use chrono::{DateTime, NaiveDateTime, Utc};
use datafusion::execution::{
    SendableRecordBatchStream,
    disk_manager::DiskManager,
    spill_file::{SpillFile, SpillWriter},
};
use futures::StreamExt;
use once_cell::sync::Lazy;
use serde_json::{Number, Value, json};
use tokio::sync::{Semaphore, mpsc};

use crate::event::format::LogSource;
use crate::handlers::http::middleware::RouteExt;
use crate::handlers::http::query::{Query, stream_for_authorized_query};
use crate::otel::metrics::{OTEL_METRICS_KNOWN_FIELD_LIST, SERIES_HASH_COLUMN};
use crate::parseable::PARSEABLE;
use crate::promql::{
    self, ExecutionBudget, Labels, QueryPlan, Sample, Series,
    partition::{Partition, ScanPlan, ScanReply},
    shard::SeriesShard,
};
use crate::rbac::{Users, role::Action};
use crate::utils::{
    actix::extract_session_key_from_req, get_tenant_id_from_request,
    header_parsing::ParseHeaderError, time::ceil_to_minute, user_auth_for_datasets,
};

const MAX_RANGE_MS: i64 = 31 * 24 * 60 * 60 * 1000;
const MAX_QUERY_BYTES: usize = 16 * 1024;
const REQUEST_CAPACITY: usize = 32;
const QUERY_CAPACITY: usize = 4;
const PREVIEW_REQUEST_CAPACITY: usize = 8;
const PREVIEW_QUERY_CAPACITY: usize = 2;
const ALERT_CAPACITY: usize = 2;
static REQUEST_SLOTS: Lazy<Arc<Semaphore>> =
    Lazy::new(|| Arc::new(Semaphore::new(REQUEST_CAPACITY)));
static QUERY_SLOTS: Lazy<Arc<Semaphore>> = Lazy::new(|| Arc::new(Semaphore::new(QUERY_CAPACITY)));
/// Previews have a separate request queue and may occupy at most two of the
/// four shared evaluator slots, leaving capacity for interactive queries.
static PREVIEW_REQUEST_SLOTS: Lazy<Arc<Semaphore>> =
    Lazy::new(|| Arc::new(Semaphore::new(PREVIEW_REQUEST_CAPACITY)));
static PREVIEW_QUERY_SLOTS: Lazy<Arc<Semaphore>> =
    Lazy::new(|| Arc::new(Semaphore::new(PREVIEW_QUERY_CAPACITY)));
/// Alerts evaluate in their own slots so dashboard load cannot starve them.
static ALERT_SLOTS: Lazy<Arc<Semaphore>> = Lazy::new(|| Arc::new(Semaphore::new(ALERT_CAPACITY)));

/// Path prefix of every PromQL route; all of them answer errors as [`ApiError`].
pub(crate) const SCOPE: &str = "/prometheus/api/v1";

pub fn scope() -> Scope {
    web::scope(SCOPE)
        .service(
            web::resource("/query")
                .route(web::get().to(instant_get).authorize(Action::Query))
                .route(web::post().to(instant_post).authorize(Action::Query)),
        )
        .service(
            web::resource("/query_range")
                .route(web::get().to(range_get).authorize(Action::Query))
                .route(web::post().to(range_post).authorize(Action::Query)),
        )
        .service(web::resource("/labels").route(web::get().to(labels_get).authorize(Action::Query)))
        .service(
            web::resource("/label/{name}/values")
                .route(web::get().to(label_values_get).authorize(Action::Query)),
        )
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

impl From<promql::PromqlError> for ApiError {
    fn from(error: promql::PromqlError) -> Self {
        match error {
            promql::PromqlError::Worker => Self::unavailable("unavailable", &error.to_string()),
            promql::PromqlError::Cancelled => {
                Self::unavailable("canceled", "PromQL query canceled")
            }
            _ => Self::execution(error.to_string()),
        }
    }
}

impl ApiError {
    fn bad(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            kind: "bad_data",
            message: message.into(),
        }
    }
    fn execution(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            kind: "execution",
            message: message.into(),
        }
    }
    fn unavailable(kind: &'static str, message: &str) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            kind,
            message: message.into(),
        }
    }
    /// A malformed request header. The message never includes the value.
    pub(crate) fn invalid_header(error: ParseHeaderError) -> Self {
        Self::bad(error.to_string())
    }
    fn auth(error: actix_web::Error) -> Self {
        Self {
            status: error.as_response_error().status_code(),
            kind: "forbidden",
            message: error.to_string(),
        }
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        self.status
    }
    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status)
            .json(json!({"status":"error","errorType":self.kind,"error":self.message}))
    }
}

async fn instant_get(req: HttpRequest) -> Result<HttpResponse, ApiError> {
    handle(req, None, false).await
}
async fn instant_post(req: HttpRequest, body: web::Bytes) -> Result<HttpResponse, ApiError> {
    handle(req, Some(body), false).await
}
async fn range_get(req: HttpRequest) -> Result<HttpResponse, ApiError> {
    handle(req, None, true).await
}
async fn range_post(req: HttpRequest, body: web::Bytes) -> Result<HttpResponse, ApiError> {
    handle(req, Some(body), true).await
}

/// Reject duplicate/unsupported options rather than silently changing query meaning.
fn parameters(req: &HttpRequest, body: Option<&[u8]>) -> Result<HashMap<String, String>, ApiError> {
    if req.query_string().len() + body.map_or(0, <[u8]>::len) > MAX_QUERY_BYTES {
        return Err(ApiError::bad("query parameters exceed 16 KiB"));
    }
    let mut params = HashMap::new();
    let mut insert = |bytes: &[u8]| -> Result<(), ApiError> {
        for (key, value) in url::form_urlencoded::parse(bytes) {
            if params
                .insert(key.into_owned(), value.into_owned())
                .is_some()
            {
                return Err(ApiError::bad("duplicate query parameter"));
            }
        }
        Ok(())
    };
    insert(req.query_string().as_bytes())?;
    if let Some(body) = body {
        let content_type = req
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if content_type.split(';').next().unwrap_or("").trim()
            != "application/x-www-form-urlencoded"
        {
            return Err(ApiError::bad(
                "POST requires application/x-www-form-urlencoded",
            ));
        }
        insert(body)?;
    }
    Ok(params)
}

fn timestamp_ms(value: &str) -> Result<i64, ApiError> {
    let ms = if let Ok(seconds) = value.parse::<f64>() {
        if !seconds.is_finite() {
            return Err(ApiError::bad("timestamp must be finite"));
        }
        let ms = (seconds * 1000.0).floor();
        if !(0.0..=253_402_300_799_000.0).contains(&ms) {
            return Err(ApiError::bad("timestamp must be between 1970 and 9999"));
        }
        ms as i64
    } else {
        DateTime::parse_from_rfc3339(value)
            .map_err(|_| ApiError::bad("expected Unix seconds or RFC3339 timestamp"))?
            .timestamp_millis()
    };
    if !(0..=253_402_300_799_000).contains(&ms) {
        return Err(ApiError::bad("timestamp must be between 1970 and 9999"));
    }
    Ok(ms)
}

fn duration_ms(value: &str) -> Result<i64, ApiError> {
    let seconds = match value.parse::<f64>() {
        Ok(seconds) => seconds,
        Err(_) => promql_parser::util::parse_duration(value)
            .map_err(|_| ApiError::bad("expected duration such as 15s or numeric seconds"))?
            .as_secs_f64(),
    };
    if !seconds.is_finite() || seconds < 0.001 || seconds > MAX_RANGE_MS as f64 / 1000.0 {
        return Err(ApiError::bad("duration must be between 1ms and 31d"));
    }
    Ok((seconds * 1000.0).round() as i64)
}

fn required<'a>(params: &'a HashMap<String, String>, key: &str) -> Result<&'a str, ApiError> {
    params
        .get(key)
        .filter(|s| !s.trim().is_empty())
        .map(String::as_str)
        .ok_or_else(|| ApiError::bad(format!("missing {key} parameter")))
}

fn dataset_from_request(
    req: &HttpRequest,
    params: &HashMap<String, String>,
) -> Result<String, ApiError> {
    let header = req
        .headers()
        .get("x-p-stream")
        .map(|value| {
            value
                .to_str()
                .map_err(|_| ApiError::bad("X-P-Stream must be valid UTF-8"))
        })
        .transpose()?;
    let parameter = params.get("stream").map(String::as_str);
    if header
        .zip(parameter)
        .is_some_and(|(header, parameter)| header != parameter)
    {
        return Err(ApiError::bad(
            "X-P-Stream and stream parameter must select the same dataset",
        ));
    }
    let dataset = header
        .or(parameter)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad("X-P-Stream header or stream parameter is required"))?;
    crate::validator::stream_name(dataset, crate::storage::StreamType::UserDefined)
        .map_err(|e| ApiError::bad(e.to_string()))?;
    Ok(dataset.to_owned())
}

async fn authorize_dataset(
    req: &HttpRequest,
    dataset: &str,
    tenant: &Option<String>,
) -> Result<(), ApiError> {
    let creds = extract_session_key_from_req(req).map_err(ApiError::auth)?;
    let permissions = Users.get_permissions(&creds);
    user_auth_for_datasets(&permissions, &[dataset.to_owned()], tenant)
        .await
        .map_err(ApiError::auth)?;
    crate::handlers::http::query::create_streams_for_distributed(vec![dataset.to_owned()], tenant)
        .await
        .map_err(|e| ApiError::execution(e.to_string()))
}

async fn labels_get(req: HttpRequest) -> Result<HttpResponse, ApiError> {
    metadata(req, None).await
}

async fn label_values_get(
    req: HttpRequest,
    name: web::Path<String>,
) -> Result<HttpResponse, ApiError> {
    metadata(req, Some(name.into_inner())).await
}

fn metadata_parameters(
    req: &HttpRequest,
) -> Result<(HashMap<String, String>, Vec<QueryPlan>), ApiError> {
    if req.query_string().len() > MAX_QUERY_BYTES {
        return Err(ApiError::bad("query parameters exceed 16 KiB"));
    }
    let mut params = HashMap::new();
    let mut selectors = Vec::new();
    for (key, value) in url::form_urlencoded::parse(req.query_string().as_bytes()) {
        if key == "match[]" {
            if selectors.len() >= 16 {
                return Err(ApiError::bad("at most 16 match[] selectors are allowed"));
            }
            let plan = QueryPlan::parse(&value).map_err(|e| ApiError::bad(e.to_string()))?;
            if !matches!(
                promql_parser::parser::parse(&value),
                Ok(promql_parser::parser::Expr::VectorSelector(vs)) if vs.at.is_none() && vs.offset.is_none()
            ) {
                return Err(ApiError::bad("match[] must be an instant-vector selector"));
            }
            selectors.push(plan);
        } else if !["stream", "start", "end", "limit"].contains(&key.as_ref()) {
            return Err(ApiError::bad(format!(
                "unsupported metadata parameter: {key}"
            )));
        } else if params
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return Err(ApiError::bad("duplicate query parameter"));
        }
    }
    Ok((params, selectors))
}

/// Metadata shares the query authorization and resource limits. It returns only
/// series this evaluator can query, so builders do not suggest unsupported types.
async fn metadata(req: HttpRequest, name: Option<String>) -> Result<HttpResponse, ApiError> {
    let (params, selectors) = metadata_parameters(&req)?;
    let dataset = dataset_from_request(&req, &params)?;
    let limit = params
        .get("limit")
        .map(|v| {
            v.parse::<usize>()
                .map_err(|_| ApiError::bad("limit must be a nonnegative integer"))
        })
        .transpose()?
        .unwrap_or(0);
    if limit > promql::MAX_SERIES {
        return Err(ApiError::bad("metadata limit cannot exceed 10000"));
    }
    let end = params
        .get("end")
        .map(|s| timestamp_ms(s))
        .transpose()?
        .unwrap_or_else(|| Utc::now().timestamp_millis());
    let start = params
        .get("start")
        .map(|s| timestamp_ms(s))
        .transpose()?
        .unwrap_or_else(|| end.saturating_sub(24 * 60 * 60 * 1000).max(0));
    if start > end || end - start > MAX_RANGE_MS {
        return Err(ApiError::bad(
            "metadata range must be ordered and at most 31d",
        ));
    }
    if name
        .as_ref()
        .is_some_and(|s| s.is_empty() || s.len() > 1024)
    {
        return Err(ApiError::bad("invalid label name"));
    }
    // Bound queued HTTP requests while allowing dashboard panels to share four
    // evaluation slots. Queue time counts against the request's total deadline.
    let _request_permit = REQUEST_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::unavailable("unavailable", "PromQL request queue is full"))?;
    let work = async {
        let tenant = get_tenant_id_from_request(&req).map_err(ApiError::invalid_header)?;
        authorize_dataset(&req, &dataset, &tenant).await?;
        let permit = QUERY_SLOTS.clone().acquire_owned().await.map_err(|_| {
            ApiError::unavailable("unavailable", "PromQL query service unavailable")
        })?;
        let plan = QueryPlan::parse("{__name__=~\".+\"}").expect("constant selector");
        let stream =
            load_batches(&plan, &dataset, &tenant, start, end, BatchPurpose::Metadata).await?;
        let body = run_scan(
            permit,
            stream,
            ScanLimits::new(promql::MAX_SERIES, promql::MAX_SCAN_BYTES),
            move |batches, budget| {
                let values = discover_label_stream(batches, &selectors, name.as_deref(), budget)?;
                let truncated = limit > 0 && values.len() > limit;
                let values: Vec<_> = values
                    .into_iter()
                    .take(if limit == 0 {
                        promql::MAX_SERIES
                    } else {
                        limit
                    })
                    .collect();
                let mut response = json!({"status":"success", "data":values});
                if truncated {
                    response["warnings"] =
                        json!(["metadata results truncated to the requested limit"]);
                }
                serde_json::to_vec(&response).map_err(|e| ApiError::execution(e.to_string()))
            },
        )
        .await?;
        Ok(HttpResponse::Ok()
            .content_type("application/json")
            .body(body))
    };
    tokio::time::timeout(Duration::from_secs(30), work)
        .await
        .map_err(|_| ApiError::unavailable("timeout", "PromQL metadata query timed out"))?
}

fn discover_label_stream(
    batches: impl Iterator<Item = Result<RecordBatch, ApiError>>,
    selectors: &[QueryPlan],
    name: Option<&str>,
    budget: &ExecutionBudget,
) -> Result<BTreeSet<String>, ApiError> {
    let mut result = BTreeSet::new();
    let mut work = 0usize;
    let matchers = selectors
        .iter()
        .flat_map(QueryPlan::selectors)
        .map(|s| s.matchers.len() + 1)
        .sum::<usize>()
        .max(1);
    let options = EncoderOptions::default();
    let mut scratch = Vec::new();
    for batch in batches {
        let batch = batch?;
        let batch = &batch;
        if batch.num_rows() == 0 {
            continue;
        }
        let mut hist = histogram::Histogram::new(batch, None);
        let metric_name = find_str_column(batch, "metric_name");
        let metric_type = find_str_column(batch, "metric_type");
        let aggregation_temporality = find_numeric_column(batch, "aggregation_temporality");
        let mut label_cols = collect_label_columns(batch, &options)?;
        let mut discover = |labels: &Labels| -> Result<(), ApiError> {
            budget.check()?;
            let bytes = labels
                .iter()
                .map(|(k, v)| k.len().saturating_add(v.len()).saturating_add(1))
                .sum::<usize>();
            work = work.saturating_add(bytes.saturating_mul(matchers));
            if work > 20_000_000 {
                return Err(ApiError::execution(
                    "metadata work limit exceeded; narrow the time range",
                ));
            }
            if !selectors.is_empty()
                && !selectors
                    .iter()
                    .flat_map(QueryPlan::selectors)
                    .any(|s| s.matches(labels))
            {
                return Ok(());
            }
            if let Some(name) = name {
                if let Some(value) = labels.get(name) {
                    result.insert(value.clone());
                }
            } else {
                result.extend(labels.keys().cloned());
            }
            if result.len() > promql::MAX_SERIES {
                return Err(ApiError::execution(
                    "metadata exceeds 10000 distinct values; narrow the query",
                ));
            }

            Ok(())
        };
        for row in 0..batch.num_rows() {
            budget.check()?;
            let mt = metric_type.as_ref().and_then(|col| col.value_at(row));
            if mt != Some("gauge")
                && !(matches!(mt, Some("sum" | "histogram" | "exponential_histogram"))
                    && aggregation_temporality
                        .as_ref()
                        .and_then(|col| col.value_at(row))
                        == Some(2.0))
            {
                continue;
            }
            let mut labels = metric_labels_at(&metric_name, &mut label_cols, row, &mut scratch)?;
            if mt == Some("histogram") {
                let base = labels.remove("__name__").unwrap();
                hist.visit(row, &base, false, |metric, le, _| {
                    labels.insert("__name__".into(), metric.into());
                    if let Some(le) = le {
                        if labels.contains_key("le") {
                            return Err(ApiError::execution(
                                "histogram has a reserved le attribute",
                            ));
                        }
                        labels.insert("le".into(), le);
                        discover(&labels)?;
                        labels.remove("le");
                        Ok(())
                    } else {
                        discover(&labels)
                    }
                })?;
            } else {
                discover(&labels)?;
            }
        }
    }
    Ok(result)
}

async fn handle(
    req: HttpRequest,
    body: Option<web::Bytes>,
    range: bool,
) -> Result<HttpResponse, ApiError> {
    let params = parameters(&req, body.as_deref())?;
    for key in params.keys() {
        let allowed = if range {
            [
                "query",
                "start",
                "end",
                "step",
                "timeout",
                "stream",
                "scan_partition",
                "series_shard",
                "stats",
                "explain",
                "cache_ttl",
            ]
            .as_slice()
        } else {
            ["query", "time", "timeout", "stream", "stats", "explain"].as_slice()
        };
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::bad(format!("unsupported parameter: {key}")));
        }
    }
    let plan = QueryPlan::parse(required(&params, "query")?).map_err(|e| match e {
        promql::PromqlError::Unsupported(_) => ApiError::execution(e.to_string()),
        _ => ApiError::bad(e.to_string()),
    })?;
    let (start, end, step) = if range {
        let start = timestamp_ms(required(&params, "start")?)?;
        let end = timestamp_ms(required(&params, "end")?)?;
        let step = duration_ms(required(&params, "step")?)?;
        if end < start || end - start > MAX_RANGE_MS {
            return Err(ApiError::bad("range must be ordered and at most 31d"));
        }
        if (end - start) / step + 1 > promql::MAX_STEPS as i64 {
            return Err(ApiError::bad("range exceeds maximum evaluation steps"));
        }
        (start, end, Some(step))
    } else {
        let time = params
            .get("time")
            .map(|v| timestamp_ms(v))
            .transpose()?
            .unwrap_or_else(|| Utc::now().timestamp_millis());
        (time, time, None)
    };
    if plan.required_history_ms() > MAX_RANGE_MS {
        return Err(ApiError::bad("selector history exceeds 31d"));
    }
    // The node derives its own grid from the original request, including
    // selector history. Only the normal authorization path can open the scan.
    let indices = |key: &str| -> Result<Option<(usize, usize)>, ApiError> {
        let Some(value) = params.get(key) else {
            return Ok(None);
        };
        let invalid = || ApiError::bad(format!("expected {key}=index/count, zero based"));
        let (index, count) = value.split_once('/').ok_or_else(invalid)?;
        Ok(Some((
            index.parse().map_err(|_| invalid())?,
            count.parse().map_err(|_| invalid())?,
        )))
    };
    let time = indices("scan_partition")?;
    let shard = indices("series_shard")?
        .map(|(index, count)| SeriesShard::new(index, count))
        .transpose()
        .map_err(|e| ApiError::bad(e.to_string()))?;
    let partition = if time.is_some() || shard.is_some() {
        let (index, count) = time.unwrap_or((0, 1));
        let grid = ScanPlan::new(&plan, start, end, step.unwrap_or_default(), count)
            .map_err(|e| ApiError::bad(e.to_string()))?;
        grid.task_count(shard.map_or(1, |s| s.count))
            .map_err(|e| ApiError::bad(e.to_string()))?;
        let Some(&part) = grid.partitions().get(index) else {
            return Err(ApiError::bad("invalid scan partition index"));
        };
        Some(part)
    } else {
        None
    };
    let stats = match params.get("stats").map(String::as_str) {
        Some("all") => true,
        None => false,
        _ => return Err(ApiError::bad("expected stats=all")),
    };
    let explain = match params.get("explain").map(String::as_str) {
        Some("true") => true,
        None | Some("false") => false,
        _ => return Err(ApiError::bad("expected boolean explain")),
    };
    let ttl = params
        .get("cache_ttl")
        .map(|v| duration_ms(v))
        .transpose()?;
    if ttl.is_some_and(|v| v > 30_000) {
        return Err(ApiError::bad("maximum cache_ttl is 30s"));
    }
    if partition.is_some() && (stats || explain || ttl.is_some()) {
        return Err(ApiError::bad(
            "partition replies cannot include stats, explain or caching",
        ));
    }
    let (start, end) = partition.map_or((start, end), |part| (part.start_ms, part.end_ms));
    let timeout_ms = params
        .get("timeout")
        .map(|v| duration_ms(v))
        .transpose()?
        .unwrap_or(30_000)
        .min(30_000);
    let dataset = dataset_from_request(&req, &params)?;
    // Bound queued HTTP requests while allowing dashboard panels to share four
    // evaluation slots. Queue time counts against the request's total deadline.
    let _request_permit = REQUEST_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::unavailable("unavailable", "PromQL request queue is full"))?;
    let work = async {
        let tenant = get_tenant_id_from_request(&req).map_err(ApiError::invalid_header)?;
        authorize_dataset(&req, &dataset, &tenant).await?;
        let mut reuse = None;
        if explain || ttl.is_some() {
            let stream = metrics_stream(&dataset, &tenant)?;
            if explain {
                return Ok(HttpResponse::Ok().json(
                    json!({"status":"success","data":profile::explain(&plan,start,end,step)?}),
                ));
            }
            if let (Some(ttl), Some(step)) = (ttl, step) {
                reuse = Some(
                    cache::RangeCache::prepare(
                        tenant.as_deref(),
                        &dataset,
                        &stream,
                        required(&params, "query")?,
                        &plan,
                        start,
                        end,
                        step,
                        Duration::from_millis(ttl as u64),
                    )
                    .ok_or_else(|| {
                        ApiError::bad("cache_ttl requires an unanchored partitionable range query")
                    })?,
                );
            }
        }
        if let (Some(part), Some(shard)) = (partition, shard) {
            let body = series_shard_query(plan, &dataset, &tenant, part, shard).await?;
            return Ok(HttpResponse::Ok()
                .content_type("application/json")
                .body(body));
        }
        let missing = reuse
            .as_ref()
            .map_or(Some((start, end)), cache::RangeReuse::missing);
        let finish = move |data: Option<promql::QueryValue>, profile: Profile| {
            let reused = reuse.as_ref().map_or(0, cache::RangeReuse::reused_steps);
            let data = match reuse {
                Some(cache) => cache.finish(data)?,
                None => data.ok_or_else(|| ApiError::execution("missing query result"))?,
            };
            if let Some(part) = partition {
                if profile.strategy == "general" {
                    return Err(ApiError::execution(
                        "scan partitions require numeric rolling input",
                    ));
                }
                return Ok(ScanReply::new(part, profile.scanned, profile.matched, data)?.encode()?);
            }
            let mut data = data.into_json();
            if stats {
                data["stats"] = profile.json(reused);
            }
            serde_json::to_vec(&json!({"status":"success","data":data}))
                .map_err(|e| ApiError::execution(e.to_string()))
        };
        let body = if let Some((start, end)) = missing {
            execute_query(
                &QUERY_SLOTS,
                plan,
                &dataset,
                &tenant,
                (start, end, step),
                partition,
                move |data, profile| finish(Some(data), profile),
            )
            .await?
        } else {
            let queued = Instant::now();
            let permit = QUERY_SLOTS.clone().acquire_owned().await.map_err(|_| {
                ApiError::unavailable("unavailable", "PromQL query service unavailable")
            })?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                finish(
                    None,
                    Profile {
                        strategy: "cache",
                        queue: queued.elapsed().as_secs_f64(),
                        ..Default::default()
                    },
                )
            })
            .await
            .map_err(|e| ApiError::execution(e.to_string()))??
        };
        Ok(HttpResponse::Ok()
            .content_type("application/json")
            .body(body))
    };
    tokio::time::timeout(Duration::from_millis(timeout_ms as u64), work)
        .await
        .map_err(|_| ApiError::unavailable("timeout", "PromQL query timed out"))?
}

fn admit_preview(slots: &Arc<Semaphore>) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
    slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::unavailable("unavailable", "PromQL preview request queue is full"))
}

/// In-process dashboard preview. Shares authorization and bounded evaluation
/// with the public endpoints, with separate admission and a two-slot budget.
pub(crate) async fn dashboard_query(
    req: &HttpRequest,
    dataset: &str,
    query: &str,
    start: i64,
    end: i64,
    step: Option<i64>,
) -> Result<Value, ApiError> {
    if query.len() > MAX_QUERY_BYTES {
        return Err(ApiError::bad("query exceeds 16 KiB"));
    }
    if start < 0 || end < start || end > 253_402_300_799_000 || end - start > MAX_RANGE_MS {
        return Err(ApiError::bad("range must be ordered and at most 31d"));
    }
    if step.is_some_and(|step| step <= 0 || (end - start) / step + 1 > promql::MAX_STEPS as i64) {
        return Err(ApiError::bad("invalid step or too many evaluation steps"));
    }
    let plan = QueryPlan::parse(query).map_err(|e| match e {
        promql::PromqlError::Unsupported(_) => ApiError::execution(e.to_string()),
        _ => ApiError::bad(e.to_string()),
    })?;
    if plan.required_history_ms() > MAX_RANGE_MS {
        return Err(ApiError::bad("selector history exceeds 31d"));
    }
    let dataset = dataset_from_request(req, &HashMap::from([("stream".into(), dataset.into())]))?;
    let _request_permit = admit_preview(&PREVIEW_REQUEST_SLOTS)?;
    tokio::time::timeout(Duration::from_secs(30), async {
        let tenant = get_tenant_id_from_request(req).map_err(ApiError::invalid_header)?;
        authorize_dataset(req, &dataset, &tenant).await?;
        let preview_permit = PREVIEW_QUERY_SLOTS
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                ApiError::unavailable("unavailable", "PromQL preview service unavailable")
            })?;
        execute_query(
            &QUERY_SLOTS,
            plan,
            &dataset,
            &tenant,
            (start, end, step),
            None,
            move |data, _| {
                // The finish closure moves into the blocking evaluator. Keep
                // this permit there too, so a caller timeout cannot release
                // preview capacity while its CPU work still occupies a slot.
                let _preview_permit = preview_permit;
                let result = data.into_json();
                if serde_json::to_vec(&result)
                    .map_err(|e| ApiError::execution(e.to_string()))?
                    .len()
                    > 1024 * 1024
                {
                    return Err(ApiError::execution(
                        "preview result exceeds 1 MiB; narrow the query",
                    ));
                }
                Ok(result)
            },
        )
        .await
    })
    .await
    .map_err(|_| ApiError::unavailable("timeout", "PromQL query timed out"))?
}

fn rolling_input() -> GroupedSeries {
    GroupedSeries {
        rolling: Some(promql::RollingInput::new(|| {
            let runtime = crate::query::QUERY_SESSION.get_ctx().runtime_env();
            QuerySpill::create(&runtime.disk_manager)
        })),
        ..Default::default()
    }
}

async fn series_shard_query(
    plan: QueryPlan,
    dataset: &str,
    tenant: &Option<String>,
    part: Partition,
    shard: SeriesShard,
) -> Result<Vec<u8>, ApiError> {
    let permit =
        QUERY_SLOTS.clone().acquire_owned().await.map_err(|_| {
            ApiError::unavailable("unavailable", "PromQL query service unavailable")
        })?;
    let stream = load_batches(
        &plan,
        dataset,
        tenant,
        part.start_ms,
        part.end_ms,
        BatchPurpose::Series(part, shard),
    )
    .await?;
    run_scan(
        permit,
        stream,
        ScanLimits::query(&plan),
        move |batches, budget| {
            let mut grouped = rolling_input();
            let mut scanned = 0;
            for batch in batches {
                let batch = batch?;
                let valid = batch
                    .column_by_name(SERIES_HASH_COLUMN)
                    .and_then(|a| a.as_any().downcast_ref::<UInt64Array>())
                    .is_some_and(|hashes| {
                        hashes.null_count() == 0 && hashes.values().iter().all(|h| shard.owns(*h))
                    });
                if !valid {
                    return Err(ApiError::execution("missing or misrouted series hash"));
                }
                scanned += batch.num_rows();
                group_rows(&plan, &mut grouped, &batch, budget)?;
            }
            let invalid = || ApiError::execution("series shards require numeric rolling input");
            let input = grouped.rolling.ok_or_else(invalid)?;
            let labels = grouped.entries.into_iter().map(|s| s.labels).collect();
            let reply = plan.rolling().ok_or_else(invalid)?.evaluate_partial(
                input,
                labels,
                part,
                shard,
                scanned,
                grouped.expanded,
                budget,
            )?;
            budget.check()?;
            Ok(reply.encode()?)
        },
    )
    .await
}

/// Shared storage/evaluation worker. Callers authorize the concrete dataset,
/// bound admission and apply a deadline before entering this service.
#[allow(clippy::too_many_arguments)]
async fn execute_query<T: Send + 'static>(
    slots: &Arc<Semaphore>,
    plan: QueryPlan,
    dataset: &str,
    tenant: &Option<String>,
    (start, end, step): (i64, i64, Option<i64>),
    partition: Option<Partition>,
    finish: impl FnOnce(promql::QueryValue, Profile) -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let queued = Instant::now();
    let permit =
        slots.clone().acquire_owned().await.map_err(|_| {
            ApiError::unavailable("unavailable", "PromQL query service unavailable")
        })?;
    let mut profile = Profile {
        queue: queued.elapsed().as_secs_f64(),
        strategy: "general",
        ..Default::default()
    };
    let scan_start = Instant::now();
    let stream = load_batches(
        &plan,
        dataset,
        tenant,
        start,
        end,
        partition.map_or(BatchPurpose::Query(step), BatchPurpose::Partition),
    )
    .await?;
    run_scan(
        permit,
        stream,
        ScanLimits::query(&plan),
        move |batches, budget| {
            let rolling = plan.rolling();
            #[cfg(all(not(target_env = "msvc"), not(feature = "hotpath")))]
            let allocations = tracing::enabled!(tracing::Level::DEBUG)
                .then(|| tikv_jemalloc_ctl::thread::allocatedp::read().ok())
                .flatten()
                .map(|counter| {
                    let start = counter.get();
                    (counter, start)
                });
            let mut grouped = if rolling.is_some() {
                rolling_input()
            } else {
                GroupedSeries::default()
            };
            for batch in batches {
                let batch = batch?;
                profile.scanned += batch.num_rows();
                group_rows(&plan, &mut grouped, &batch, budget)?;
            }
            profile.matched = grouped.expanded;
            profile.series = grouped.entries.len();
            profile.scan = scan_start.elapsed().as_secs_f64();
            let eval_start = Instant::now();
            let data = if let (Some(rolling), Some(input)) = (rolling, grouped.rolling.take()) {
                profile.spill = input.evaluation_spill_bytes();
                let labels = grouped.entries.into_iter().map(|s| s.labels).collect();
                #[cfg(unix)]
                let mut workers = if rolling.supports_workers() {
                    rank_workers(&PARSEABLE.options.promql_worker_sockets, budget)?
                } else {
                    Vec::new()
                };
                #[cfg(not(unix))]
                let mut workers = Vec::new();
                let result = rolling.evaluate_with_workers(
                    input,
                    labels,
                    (start, end, step),
                    budget,
                    &mut workers,
                )?;
                profile.strategy = if workers.is_empty() {
                    "rolling"
                } else {
                    "rolling_workers"
                };
                profile.workers = workers.iter().map(|w| w.stats()).collect();
                if tracing::enabled!(tracing::Level::DEBUG) {
                    #[cfg(all(not(target_env = "msvc"), not(feature = "hotpath")))]
                    let alloc_bytes =
                        allocations.map(|(counter, start)| counter.get().wrapping_sub(start));
                    #[cfg(any(target_env = "msvc", feature = "hotpath"))]
                    let alloc_bytes: Option<u64> = None;
                    tracing::debug!(
                        scanned=profile.scanned,
                        matched = grouped.expanded,
                        state_bytes = budget.peak_state_bytes(),
                        coordinator_alloc_bytes = ?alloc_bytes,
                        "PromQL rolling evaluation complete"
                    );
                    for (worker, connection) in workers.iter().enumerate() {
                        let stats = connection.stats();
                        tracing::debug!(
                            worker,
                            series = stats.series,
                            samples = stats.samples,
                            live_samples = stats.live_samples,
                            rates = stats.rates,
                            partial_sums = stats.partial_sums,
                            state_bytes = stats.peak_state_bytes,
                            "PromQL partial sums merged"
                        );
                    }
                }
                result
            } else {
                let series = finish_series(grouped, budget)?;
                match step {
                    Some(step) => {
                        promql::evaluate_range_with_budget(&plan, &series, start, end, step, budget)
                    }
                    None => promql::evaluate_with_budget(&plan, &series, end, budget),
                }?
            };
            budget.check()?;
            profile.eval = eval_start.elapsed().as_secs_f64();
            profile.peak = budget.peak_state_bytes();
            finish(data, profile)
        },
    )
    .await
}

// Only the blocking consumer owns grouped state. Reserve space before polling
// DataFusion so a slow converter can queue at most one additional batch here.
// An explicit end marker distinguishes success from a cancelled producer.
async fn run_scan<T: Send + 'static>(
    permit: tokio::sync::OwnedSemaphorePermit,
    stream: Option<SendableRecordBatchStream>,
    limits: ScanLimits,
    work: impl FnOnce(Scan, &mut ExecutionBudget) -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let (tx, rx) = mpsc::channel(1);
    let producer = async move {
        if let Some(mut stream) = stream {
            while let Ok(slot) = tx.reserve().await {
                match stream.next().await {
                    Some(Ok(batch)) => slot.send(Some(batch)),
                    Some(Err(e)) => return Err(ApiError::execution(e.to_string())),
                    None => break,
                }
            }
        }
        let _ = tx.send(None).await;
        Ok(())
    };
    let consumer = run_worker(permit, move |budget| {
        let scan = Scan { rx, limits };
        work(scan, budget)
    });
    let (_, result) = tokio::try_join!(producer, consumer)?;
    Ok(result)
}

struct Scan {
    rx: mpsc::Receiver<Option<RecordBatch>>,
    limits: ScanLimits,
}

impl Iterator for Scan {
    type Item = Result<RecordBatch, ApiError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.rx.blocking_recv() {
            Some(Some(mut batch)) => Some(self.limits.admit(&mut batch).map(|()| batch)),
            Some(None) => None,
            None => Some(Err(ApiError::unavailable(
                "canceled",
                "PromQL scan canceled",
            ))),
        }
    }
}

/// Keep the permit on the worker until it actually stops. The guard stays on
/// the caller so timeout, client disconnect and task abort all signal it.
async fn run_worker<T: Send + 'static>(
    permit: tokio::sync::OwnedSemaphorePermit,
    work: impl FnOnce(&mut ExecutionBudget) -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let (mut budget, _cancel_on_drop) = ExecutionBudget::cancellable();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        budget.check()?;
        work(&mut budget)
    })
    .await
    .map_err(|_| ApiError::execution("PromQL worker failed"))?
}

fn alert_query_plan(query: &str) -> Result<QueryPlan, String> {
    let plan = QueryPlan::parse(query).map_err(|e| e.to_string())?;
    if !plan.is_instant_vector() {
        return Err("PromQL alerts require an instant-vector expression".into());
    }
    if plan.required_history_ms() > MAX_RANGE_MS {
        return Err("selector history exceeds 31d".into());
    }
    Ok(plan)
}

pub(crate) fn validate_alert_expression(query: &str) -> Result<(), String> {
    alert_query_plan(query).map(|_| ())
}

fn alert_vector(data: promql::QueryValue, presence: bool) -> Result<Vec<(Labels, f64)>, ApiError> {
    let promql::QueryValue::Vector(samples) = data else {
        return Err(ApiError::execution(
            "PromQL alerts require an instant vector",
        ));
    };
    samples
        .into_iter()
        .map(|point| {
            // An imported alert tests vector membership. Preserve finite values
            // for messages, using 1 for presence when no JSON number exists.
            if presence && (point.histogram.is_some() || !point.sample.value.is_finite()) {
                return Ok((point.labels, 1.0));
            }
            if point.histogram.is_some() {
                return Err(ApiError::execution(
                    "reduce native histograms to numeric values for alerts",
                ));
            }
            if !point.sample.value.is_finite() {
                return Err(ApiError::execution(
                    "PromQL alert returned a non-finite value",
                ));
            }
            Ok((point.labels, point.sample.value))
        })
        .collect()
}

/// Why an alert evaluation produced no samples. `Busy` failures (no capacity
/// within the deadline) say nothing about the data, so callers may keep
/// pending state across them.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AlertQueryError {
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    Failed(String),
}

/// Evaluate an alert after its persisted execution identity has been authorized
/// for this dataset and tenant. Never call this with an untrusted dataset alone.
pub(crate) async fn execute_alert_instant(
    dataset: &str,
    query: &str,
    tenant: &Option<String>,
    presence: bool,
) -> Result<Vec<(Labels, f64)>, AlertQueryError> {
    if !matches!(
        PARSEABLE.options.mode,
        crate::option::Mode::All | crate::option::Mode::Query
    ) {
        return Err(AlertQueryError::Failed(
            "Community PromQL alerts require All or Query mode".into(),
        ));
    }
    let plan = alert_query_plan(query).map_err(AlertQueryError::Failed)?;
    // Alerts bypass interactive admission and wait for a dedicated slot, so a
    // busy dashboard cannot make a hold fail during the incident it watches.
    let work = async {
        crate::handlers::http::query::create_streams_for_distributed(
            vec![dataset.to_owned()],
            tenant,
        )
        .await
        .map_err(|e| ApiError::execution(e.to_string()))?;
        let now = Utc::now().timestamp_millis();
        execute_query(
            &ALERT_SLOTS,
            plan,
            dataset,
            tenant,
            (now, now, None),
            None,
            move |data, _| alert_vector(data, presence),
        )
        .await
    };
    tokio::time::timeout(Duration::from_secs(30), work)
        .await
        .map_err(|_| AlertQueryError::Busy("PromQL alert query timed out".into()))?
        .map_err(|e| match e.status {
            StatusCode::SERVICE_UNAVAILABLE => AlertQueryError::Busy(e.to_string()),
            _ => AlertQueryError::Failed(e.to_string()),
        })
}

fn sql_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn sql_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}
fn sample_predicate(from: i64, through: i64) -> String {
    let stop = through + 1;
    format!(
        r#"CAST("time_unix_nano" AS TIMESTAMP) >= to_timestamp_millis({from}) AND CAST("time_unix_nano" AS TIMESTAMP) < to_timestamp_millis({stop})"#
    )
}

/// Keep each selector's time and label predicates together. The outer scan
/// window is only a partition hint and may include delayed ingestion.
fn scan_predicate(
    plan: &QueryPlan,
    schema: &arrow_schema::Schema,
    start: i64,
    end: i64,
    purpose: BatchPurpose,
) -> Result<Option<(i64, i64, String)>, ApiError> {
    if matches!(purpose, BatchPurpose::Metadata) {
        return Ok(Some((start, end, sample_predicate(start, end))));
    }
    let mut from = i64::MAX;
    let mut through = i64::MIN;
    let mut clauses = Vec::new();
    for selector in plan.selectors() {
        let (left, right) = match purpose {
            BatchPurpose::Partition(part) | BatchPurpose::Series(part, _) => {
                (part.sample_from_ms, part.sample_through_ms)
            }
            BatchPurpose::Query(step) => selector
                .sample_bounds(start, end, step)
                .map_err(|e| ApiError::bad(e.to_string()))?,
            BatchPurpose::Metadata => unreachable!(),
        };
        if right < 0 || left > right {
            continue;
        }
        if right > 253_402_300_799_000 {
            return Err(ApiError::bad("selector timestamp exceeds year 9999"));
        }
        let left = left.max(0);
        from = from.min(left);
        through = through.max(right);
        let mut terms = vec![sample_predicate(left, right)];
        if let BatchPurpose::Series(_, shard) = purpose {
            if !schema
                .field_with_name(SERIES_HASH_COLUMN)
                .is_ok_and(|f| f.data_type() == &DataType::UInt64)
            {
                return Err(ApiError::execution(
                    "series shards require stored UInt64 series hashes",
                ));
            }
            // Keep nulls visible so mixed legacy data fails closed in the consumer.
            let hash = sql_ident(SERIES_HASH_COLUMN);
            terms.push(format!(
                "({hash} IS NULL OR {hash} % arrow_cast({}, 'UInt64') = arrow_cast({}, 'UInt64'))",
                shard.count, shard.index
            ));
        }
        if let Some(metric) = &selector.metric {
            terms.push(histogram::predicate(metric, schema));
        }
        for matcher in &selector.matchers {
            if !matches!(matcher.op, promql_parser::label::MatchOp::Equal) {
                continue;
            }
            // Numeric/JSON labels use the evaluator's stringification. Missing
            // and null labels can match empty strings, so leave those to Rust.
            if matcher.name == "__name__" {
                terms.push(histogram::predicate(&matcher.value, schema));
                continue;
            }
            let column = if matcher.name != "le"
                && !matcher.value.is_empty()
                && is_label_field(&matcher.name)
                && schema.field_with_name(&matcher.name).is_ok_and(|field| {
                    matches!(
                        field.data_type(),
                        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                    )
                }) {
                &matcher.name
            } else {
                continue;
            };
            terms.push(format!(
                "{} = {}",
                sql_ident(column),
                sql_string(&matcher.value)
            ));
        }
        clauses.push(format!("({})", terms.join(" AND ")));
    }
    Ok((!clauses.is_empty()).then(|| (from, through, clauses.join(" OR "))))
}

fn rfc3339(ms: i64) -> Result<String, ApiError> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339())
        .ok_or_else(|| ApiError::bad("timestamp out of range"))
}

#[derive(Clone, Copy)]
enum BatchPurpose {
    Partition(Partition),
    Series(Partition, SeriesShard),
    Query(Option<i64>),
    Metadata,
}

fn metrics_stream(
    dataset: &str,
    tenant: &Option<String>,
) -> Result<crate::parseable::StreamRef, ApiError> {
    let stream = PARSEABLE
        .get_stream(dataset, tenant)
        .map_err(|e| ApiError::bad(e.to_string()))?;
    if !stream
        .get_log_source()
        .iter()
        .any(|source| source.log_source_format == LogSource::OtelMetrics)
    {
        return Err(ApiError::bad(
            "X-P-Stream must select an otel-metrics dataset",
        ));
    }
    Ok(stream)
}

async fn load_batches(
    plan: &QueryPlan,
    dataset: &str,
    tenant: &Option<String>,
    start: i64,
    end: i64,
    purpose: BatchPurpose,
) -> Result<Option<SendableRecordBatchStream>, ApiError> {
    let stream = metrics_stream(dataset, tenant)?;
    if plan.selectors().is_empty() {
        return Ok(None);
    }
    let schema = stream.get_schema();
    if schema.fields().is_empty() {
        return Ok(None);
    }
    for name in ["metric_name", "time_unix_nano"] {
        if schema.field_with_name(name).is_err() {
            return Err(ApiError::execution(format!("dataset is missing {name}")));
        }
    }
    let metadata_only = matches!(purpose, BatchPurpose::Metadata);
    let Some((from, through, predicate)) = scan_predicate(plan, &schema, start, end, purpose)?
    else {
        return Ok(None);
    };
    // Discovery groups physical labels in SQL, so a busy stream with millions
    // of repeated samples does not exhaust the sample evaluator's input bound.
    let (projection, type_filter, row_limit) = if metadata_only {
        if schema.field_with_name("metric_type").is_err() {
            return Err(ApiError::execution("dataset is missing metric_type"));
        }
        let mut fields = label_projection(
            &schema,
            &[
                "metric_name",
                "metric_type",
                "aggregation_temporality",
                histogram::BOUNDS,
            ],
        );
        // Keep discovery independent of ever-changing counter values.
        if schema.field_with_name("data_point_sum").is_ok() {
            fields.push_str(r#", ("data_point_sum" IS NOT NULL) AS "data_point_sum""#);
        }
        let cumulative = schema.field_with_name("aggregation_temporality").is_ok();
        let mut types = Vec::new();
        if schema.field_with_name("data_point_value").is_ok() {
            types.push(r#"("metric_type" = 'gauge' AND "data_point_value" IS NOT NULL)"#);
            if cumulative {
                types.push(r#"("metric_type" = 'sum' AND "aggregation_temporality" = 2 AND "data_point_value" IS NOT NULL)"#);
            }
        }
        if cumulative && schema.field_with_name("data_point_count").is_ok() {
            types.push(r#"("metric_type" IN ('histogram','exponential_histogram') AND "aggregation_temporality" = 2 AND "data_point_count" IS NOT NULL)"#);
        }
        if types.is_empty() {
            return Ok(None);
        }
        let types = types.join(" OR ");
        let flags = if schema.field_with_name("data_point_flags").is_ok() {
            " AND (COALESCE(CAST(\"data_point_flags\" AS BIGINT), 0) & 1) = 0"
        } else {
            ""
        };
        (
            format!("DISTINCT {fields}"),
            format!(" AND ({types}){flags}"),
            promql::MAX_SERIES,
        )
    } else {
        // A _count replay does not need the potentially wide bucket arrays.
        let mut fields = histogram::projection(plan);
        if matches!(purpose, BatchPurpose::Series(..)) {
            fields.push(SERIES_HASH_COLUMN);
        }
        (
            label_projection(&schema, &fields),
            String::new(),
            ScanLimits::query(plan).rows_left,
        )
    };
    let query = format!(
        "SELECT {projection} FROM {} WHERE ({predicate}){type_filter} LIMIT {}",
        sql_ident(dataset),
        row_limit + 1
    );
    // The SQL API's automatic time predicate normally uses ingestion time.
    // Widen that predicate by the configured ingest delay to keep delayed
    // samples, or to the dataset's lifetime when the bound is disabled. The
    // explicit predicate above always filters by the original metric time.
    let time_partition = stream.get_time_partition();
    if time_partition
        .as_deref()
        .is_some_and(|name| name != "time_unix_nano")
    {
        return Err(ApiError::execution(
            "PromQL requires ingestion-time partitioning or time_unix_nano partitioning",
        ));
    }
    let partitioned_by_sample = time_partition.is_some();
    let created_at = stream
        .metadata
        .read()
        .map_err(|_| ApiError::execution("dataset metadata unavailable"))?
        .created_at
        .clone();
    let created_ms = DateTime::parse_from_rfc3339(&created_at)
        .map(|time| time.timestamp_millis().max(0))
        .unwrap_or(0);
    let (start_time, end_time) = sample_scan_bounds(
        from,
        through,
        created_ms,
        Utc::now().timestamp_millis(),
        PARSEABLE.options.promql_max_ingest_delay,
        partitioned_by_sample,
    )?;
    let request = Query {
        query,
        start_time,
        end_time,
        send_null: false,
        fields: false,
        streaming: true,
        filter_tags: None,
    };
    stream_for_authorized_query(&request, &[dataset.to_owned()], tenant)
        .await
        .map(Some)
        .map_err(|e| ApiError::execution(e.to_string()))
}

struct ScanLimits {
    rows_left: usize,
    bytes_left: usize,
    max_bytes: usize,
}

impl ScanLimits {
    fn query(plan: &QueryPlan) -> Self {
        if plan.rolling().is_some() {
            // The external sort releases batches as it consumes them. Bound
            // cumulative scan work separately from the live Arrow batch.
            Self {
                rows_left: promql::MAX_ROLLING_SAMPLES,
                bytes_left: promql::MAX_SCAN_BYTES.saturating_mul(512),
                max_bytes: promql::MAX_SCAN_BYTES,
            }
        } else {
            Self::new(promql::MAX_INPUT_SAMPLES, promql::MAX_SCAN_BYTES)
        }
    }

    fn new(rows: usize, bytes: usize) -> Self {
        Self {
            rows_left: rows,
            bytes_left: bytes,
            max_bytes: bytes,
        }
    }

    // Charge the entire scan, including rows later discarded by Rust matchers.
    // Released batches cannot be deduplicated by buffer address: the allocator
    // may already have reused their storage. Count live view bytes across batches
    // and check physical backing within each batch before conversion.
    fn admit(&mut self, batch: &mut RecordBatch) -> Result<(), ApiError> {
        self.rows_left = self
            .rows_left
            .checked_sub(batch.num_rows())
            .ok_or_else(|| {
                ApiError::execution(
                    "input sample/series limit exceeded; narrow the query or time range",
                )
            })?;
        let oversized = || ApiError::execution("input data exceeds 64 MiB; narrow the query");
        let logical_bytes = batch_logical_memory_size(batch);
        if logical_bytes > self.max_bytes {
            return Err(oversized());
        }
        self.bytes_left = self.bytes_left.checked_sub(logical_bytes).ok_or_else(|| {
            ApiError::execution("cumulative scan byte limit exceeded; narrow the query")
        })?;
        let raw = batch.get_array_memory_size();
        if raw > self.max_bytes || (raw > 4096 && raw > logical_bytes.saturating_mul(2)) {
            compact_bloated_view_columns(batch)?;
            if batch.get_array_memory_size() > self.max_bytes
                && batches_dedup_memory_size(std::slice::from_ref(batch)) > self.max_bytes
            {
                return Err(oversized());
            }
        }
        Ok(())
    }
}

fn byte_view_live_data<T: ByteViewType>(arr: &GenericByteViewArray<T>) -> usize {
    // Without backing buffers every value is inline. A slice can retain
    // buffers from its parent, so count referenced bytes whenever any exist.
    if arr.data_buffers().is_empty() {
        0
    } else {
        arr.total_buffer_bytes_used()
    }
}

fn byte_view_logical_memory_size<T: ByteViewType>(arr: &GenericByteViewArray<T>) -> usize {
    let live_views = arr.len().saturating_mul(std::mem::size_of::<u128>());
    let live_data = byte_view_live_data(arr);
    let live_nulls = if arr.nulls().is_some() {
        arr.len().div_ceil(8)
    } else {
        0
    };
    std::mem::size_of::<GenericByteViewArray<T>>()
        .saturating_add(live_views)
        .saturating_add(live_data)
        .saturating_add(live_nulls)
}

fn batch_logical_memory_size(batch: &RecordBatch) -> usize {
    batch
        .columns()
        .iter()
        .map(|col| match col.data_type() {
            DataType::Utf8View => byte_view_logical_memory_size(
                col.as_any()
                    .downcast_ref::<StringViewArray>()
                    .expect("StringViewArray"),
            ),
            DataType::BinaryView => byte_view_logical_memory_size(
                col.as_any()
                    .downcast_ref::<BinaryViewArray>()
                    .expect("BinaryViewArray"),
            ),
            _ => col.get_array_memory_size(),
        })
        .fold(0usize, usize::saturating_add)
}

fn compact_byte_view_array<T: ByteViewType>(
    arr: &GenericByteViewArray<T>,
) -> Result<Option<ArrayRef>, ApiError> {
    const MIN_COMPACT_BYTES: usize = 4096;
    let backing_capacity: usize = arr.data_buffers().iter().map(Buffer::capacity).sum();
    let views_capacity = arr.views().inner().capacity();
    let nulls_capacity = arr.nulls().map_or(0, |n| n.buffer().capacity());
    let live_data = byte_view_live_data(arr);
    let live_views = arr.len().saturating_mul(std::mem::size_of::<u128>());
    let live_nulls = if arr.nulls().is_some() {
        arr.len().div_ceil(8)
    } else {
        0
    };

    let data_bloated = backing_capacity > MIN_COMPACT_BYTES && live_data <= backing_capacity / 2;
    let views_bloated = views_capacity > MIN_COMPACT_BYTES && live_views <= views_capacity / 2;
    let nulls_bloated = nulls_capacity > MIN_COMPACT_BYTES && live_nulls <= nulls_capacity / 2;
    if !data_bloated && !views_bloated && !nulls_bloated {
        return Ok(None);
    }

    let compact_nulls = || {
        arr.nulls().map(|n| {
            if nulls_bloated {
                NullBuffer::from_iter(n.iter())
            } else {
                n.clone()
            }
        })
    };

    let compacted = if live_data > 0 {
        let gc = arr.gc();
        if nulls_bloated {
            GenericByteViewArray::<T>::try_new(
                gc.views().clone(),
                gc.data_buffers().to_vec(),
                compact_nulls(),
            )
            .map_err(|e| ApiError::execution(e.to_string()))?
        } else {
            gc
        }
    } else if views_bloated || nulls_bloated {
        let views = if views_bloated {
            ScalarBuffer::from(arr.views().to_vec())
        } else {
            arr.views().clone()
        };
        GenericByteViewArray::<T>::try_new(views, Vec::new(), compact_nulls())
            .map_err(|e| ApiError::execution(e.to_string()))?
    } else {
        arr.gc()
    };

    Ok(Some(Arc::new(compacted) as ArrayRef))
}

fn compact_bloated_view_columns(batch: &mut RecordBatch) -> Result<(), ApiError> {
    let mut compacted_cols: Option<Vec<ArrayRef>> = None;
    for (idx, col) in batch.columns().iter().enumerate() {
        let replacement = match col.data_type() {
            DataType::Utf8View => compact_byte_view_array(
                col.as_any()
                    .downcast_ref::<StringViewArray>()
                    .expect("StringViewArray"),
            )?,
            DataType::BinaryView => compact_byte_view_array(
                col.as_any()
                    .downcast_ref::<BinaryViewArray>()
                    .expect("BinaryViewArray"),
            )?,
            _ => None,
        };
        if let Some(new_col) = replacement {
            let cols = compacted_cols.get_or_insert_with(|| batch.columns().to_vec());
            cols[idx] = new_col;
        }
    }
    if let Some(cols) = compacted_cols {
        *batch = RecordBatch::try_new_with_options(
            batch.schema(),
            cols,
            &RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
        )
        .map_err(|e| ApiError::execution(e.to_string()))?;
    }
    Ok(())
}

fn byte_view_dedup_memory_size<T: ByteViewType>(
    arr: &GenericByteViewArray<T>,
    seen_buffers: &mut HashSet<(usize, usize)>,
) -> usize {
    let mut sum = std::mem::size_of::<GenericByteViewArray<T>>();
    let mut add_buf = |buf: &Buffer| {
        let cap = buf.capacity();
        if cap > 0 && seen_buffers.insert((buf.data_ptr().as_ptr() as usize, cap)) {
            sum = sum.saturating_add(cap);
        }
    };
    for buf in arr.data_buffers() {
        add_buf(buf);
    }
    add_buf(arr.views().inner());
    if let Some(nulls) = arr.nulls() {
        add_buf(nulls.buffer());
    }
    sum
}

fn batches_dedup_memory_size(batches: &[RecordBatch]) -> usize {
    let mut seen_buffers = HashSet::new();
    let mut total = 0usize;
    for batch in batches {
        for col in batch.columns() {
            let size = match col.data_type() {
                DataType::Utf8View => byte_view_dedup_memory_size(
                    col.as_any()
                        .downcast_ref::<StringViewArray>()
                        .expect("StringViewArray"),
                    &mut seen_buffers,
                ),
                DataType::BinaryView => byte_view_dedup_memory_size(
                    col.as_any()
                        .downcast_ref::<BinaryViewArray>()
                        .expect("BinaryViewArray"),
                    &mut seen_buffers,
                ),
                _ => col.get_array_memory_size(),
            };
            total = total.saturating_add(size);
        }
    }
    total
}

/// `startTime` and `endTime` of the SQL scan that reads the samples timestamped
/// within `[from, end]`: that range itself when the dataset is partitioned by
/// sample time, and the ingestion window otherwise.
///
/// The query layer scans whole minutes. It truncates the start to its minute,
/// and takes an end on a minute boundary as the bound, so the end is rounded up
/// to the next boundary here. The scan then covers the window, including the
/// samples of the current minute when the window ends at `now`, however long
/// the request waits before it is resolved. An end inside a minute would be cut
/// back to the start of that minute once the minute is over. The SQL keeps its
/// own exact sample-time predicate.
fn sample_scan_bounds(
    from: i64,
    end: i64,
    created_ms: i64,
    now_ms: i64,
    delay_minutes: u64,
    partitioned_by_sample: bool,
) -> Result<(String, String), ApiError> {
    let (start, stop) = if partitioned_by_sample {
        (from, end.saturating_add(1))
    } else {
        ingestion_window(from, end, created_ms, now_ms, delay_minutes)
    };
    let stop = DateTime::<Utc>::from_timestamp_millis(stop)
        .and_then(ceil_to_minute)
        .ok_or_else(|| ApiError::bad("timestamp out of range"))?;
    Ok((rfc3339(start)?, stop.to_rfc3339()))
}

/// Ingestion-time window `[start, end)` that holds samples timestamped within
/// `[from, end]` when they arrive at most `delay_minutes` late (or early, from
/// producer clock skew). A zero delay scans the dataset's whole lifetime.
fn ingestion_window(
    from: i64,
    end: i64,
    created_ms: i64,
    now_ms: i64,
    delay_minutes: u64,
) -> (i64, i64) {
    let latest = now_ms.saturating_add(1000);
    if delay_minutes == 0 {
        return (created_ms, latest);
    }
    let delay = i64::try_from(delay_minutes)
        .unwrap_or(i64::MAX)
        .saturating_mul(60_000);
    let start = from.saturating_sub(delay).max(created_ms);
    let stop = end.saturating_add(1).saturating_add(delay).min(latest);
    // Keep a non-empty window for queries entirely before the dataset existed
    // or in the future; the explicit sample-time predicate still applies.
    (start.min(stop.saturating_sub(1)), stop)
}

/// Label columns plus the named known columns that exist in `schema`.
fn label_projection(schema: &arrow_schema::Schema, columns: &[&str]) -> String {
    schema
        .fields()
        .iter()
        .filter(|f| is_label_field(f.name()) || columns.contains(&f.name().as_str()))
        .map(|f| sql_ident(f.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn sample_timestamp_str(text: &str) -> Result<i64, ApiError> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Ok(t.timestamp_millis());
    }
    // Arrow timestamps without a timezone serialize without a trailing Z.
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .map(|t| t.and_utc().timestamp_millis())
        .map_err(|_| ApiError::execution("invalid metric timestamp"))
}

enum StrColumn<'a> {
    Utf8(&'a StringArray),
    LargeUtf8(&'a LargeStringArray),
    Utf8View(&'a StringViewArray),
}

impl<'a> StrColumn<'a> {
    fn from_array(array: &'a dyn Array) -> Option<Self> {
        match array.data_type() {
            DataType::Utf8 => array.as_any().downcast_ref::<StringArray>().map(Self::Utf8),
            DataType::LargeUtf8 => array
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .map(Self::LargeUtf8),
            DataType::Utf8View => array
                .as_any()
                .downcast_ref::<StringViewArray>()
                .map(Self::Utf8View),
            _ => None,
        }
    }

    #[inline]
    fn value_at(&self, row: usize) -> Option<&'a str> {
        match self {
            Self::Utf8(arr) => (!arr.is_null(row)).then(|| arr.value(row)),
            Self::LargeUtf8(arr) => (!arr.is_null(row)).then(|| arr.value(row)),
            Self::Utf8View(arr) => (!arr.is_null(row)).then(|| arr.value(row)),
        }
    }
}

fn find_str_column<'a>(batch: &'a RecordBatch, name: &str) -> Option<StrColumn<'a>> {
    batch
        .schema_ref()
        .index_of(name)
        .ok()
        .and_then(|idx| StrColumn::from_array(batch.column(idx).as_ref()))
}

enum NumericColumn<'a> {
    Float64(&'a Float64Array),
    Float32(&'a Float32Array),
    Float16(&'a Float16Array),
    Int64(&'a Int64Array),
    Int32(&'a Int32Array),
    Int16(&'a Int16Array),
    Int8(&'a Int8Array),
    UInt64(&'a UInt64Array),
    UInt32(&'a UInt32Array),
    UInt16(&'a UInt16Array),
    UInt8(&'a UInt8Array),
}

impl<'a> NumericColumn<'a> {
    fn from_array(array: &'a dyn Array) -> Option<Self> {
        match array.data_type() {
            DataType::Float64 => array
                .as_any()
                .downcast_ref::<Float64Array>()
                .map(Self::Float64),
            DataType::Float32 => array
                .as_any()
                .downcast_ref::<Float32Array>()
                .map(Self::Float32),
            DataType::Float16 => array
                .as_any()
                .downcast_ref::<Float16Array>()
                .map(Self::Float16),
            DataType::Int64 => array.as_any().downcast_ref::<Int64Array>().map(Self::Int64),
            DataType::Int32 => array.as_any().downcast_ref::<Int32Array>().map(Self::Int32),
            DataType::Int16 => array.as_any().downcast_ref::<Int16Array>().map(Self::Int16),
            DataType::Int8 => array.as_any().downcast_ref::<Int8Array>().map(Self::Int8),
            DataType::UInt64 => array
                .as_any()
                .downcast_ref::<UInt64Array>()
                .map(Self::UInt64),
            DataType::UInt32 => array
                .as_any()
                .downcast_ref::<UInt32Array>()
                .map(Self::UInt32),
            DataType::UInt16 => array
                .as_any()
                .downcast_ref::<UInt16Array>()
                .map(Self::UInt16),
            DataType::UInt8 => array.as_any().downcast_ref::<UInt8Array>().map(Self::UInt8),
            _ => None,
        }
    }

    #[inline]
    fn value_at(&self, row: usize) -> Option<f64> {
        match self {
            Self::Float64(arr) => (!arr.is_null(row))
                .then(|| arr.value(row))
                .filter(|v| v.is_finite()),
            Self::Float32(arr) => (!arr.is_null(row))
                .then(|| f64::from(arr.value(row)))
                .filter(|v| v.is_finite()),
            Self::Float16(arr) => (!arr.is_null(row))
                .then(|| arr.value(row).to_f64())
                .filter(|v| v.is_finite()),
            Self::Int64(arr) => (!arr.is_null(row)).then(|| arr.value(row) as f64),
            Self::Int32(arr) => (!arr.is_null(row)).then(|| f64::from(arr.value(row))),
            Self::Int16(arr) => (!arr.is_null(row)).then(|| f64::from(arr.value(row))),
            Self::Int8(arr) => (!arr.is_null(row)).then(|| f64::from(arr.value(row))),
            Self::UInt64(arr) => (!arr.is_null(row)).then(|| arr.value(row) as f64),
            Self::UInt32(arr) => (!arr.is_null(row)).then(|| f64::from(arr.value(row))),
            Self::UInt16(arr) => (!arr.is_null(row)).then(|| f64::from(arr.value(row))),
            Self::UInt8(arr) => (!arr.is_null(row)).then(|| f64::from(arr.value(row))),
        }
    }
}

fn find_numeric_column<'a>(batch: &'a RecordBatch, name: &str) -> Option<NumericColumn<'a>> {
    batch
        .schema_ref()
        .index_of(name)
        .ok()
        .and_then(|idx| NumericColumn::from_array(batch.column(idx).as_ref()))
}

enum TimestampColumn<'a> {
    Second(&'a TimestampSecondArray),
    Millisecond(&'a TimestampMillisecondArray),
    Microsecond(&'a TimestampMicrosecondArray),
    Nanosecond(&'a TimestampNanosecondArray),
    Str(StrColumn<'a>),
    Invalid(&'a dyn Array),
}

impl<'a> TimestampColumn<'a> {
    fn try_from_batch(batch: &'a RecordBatch, name: &str) -> Result<Option<Self>, ApiError> {
        let Ok(idx) = batch.schema_ref().index_of(name) else {
            return Ok(None);
        };
        let array = batch.column(idx).as_ref();
        match array.data_type() {
            DataType::Timestamp(unit, tz) => {
                if let Some(tz) = tz {
                    tz.parse::<Tz>()
                        .map_err(|e| ApiError::execution(e.to_string()))?;
                }
                let col = match unit {
                    TimeUnit::Second => Self::Second(
                        array
                            .as_any()
                            .downcast_ref::<TimestampSecondArray>()
                            .expect("TimestampSecondArray"),
                    ),
                    TimeUnit::Millisecond => Self::Millisecond(
                        array
                            .as_any()
                            .downcast_ref::<TimestampMillisecondArray>()
                            .expect("TimestampMillisecondArray"),
                    ),
                    TimeUnit::Microsecond => Self::Microsecond(
                        array
                            .as_any()
                            .downcast_ref::<TimestampMicrosecondArray>()
                            .expect("TimestampMicrosecondArray"),
                    ),
                    TimeUnit::Nanosecond => Self::Nanosecond(
                        array
                            .as_any()
                            .downcast_ref::<TimestampNanosecondArray>()
                            .expect("TimestampNanosecondArray"),
                    ),
                };
                Ok(Some(col))
            }
            _ => {
                if let Some(str_col) = StrColumn::from_array(array) {
                    Ok(Some(Self::Str(str_col)))
                } else {
                    Ok(Some(Self::Invalid(array)))
                }
            }
        }
    }

    #[inline]
    fn value_at(&self, row: usize) -> Result<i64, ApiError> {
        let missing = || ApiError::execution("missing metric timestamp");
        let invalid = || ApiError::execution("invalid metric timestamp");
        match self {
            Self::Second(arr) => {
                if arr.is_null(row) {
                    return Err(missing());
                }
                DateTime::from_timestamp(arr.value(row), 0)
                    .map(|t| t.timestamp_millis())
                    .ok_or_else(invalid)
            }
            Self::Millisecond(arr) => {
                if arr.is_null(row) {
                    return Err(missing());
                }
                DateTime::from_timestamp_millis(arr.value(row))
                    .map(|t| t.timestamp_millis())
                    .ok_or_else(invalid)
            }
            Self::Microsecond(arr) => {
                if arr.is_null(row) {
                    return Err(missing());
                }
                DateTime::from_timestamp_micros(arr.value(row))
                    .map(|t| t.timestamp_millis())
                    .ok_or_else(invalid)
            }
            Self::Nanosecond(arr) => {
                if arr.is_null(row) {
                    return Err(missing());
                }
                Ok(DateTime::from_timestamp_nanos(arr.value(row)).timestamp_millis())
            }
            Self::Str(col) => sample_timestamp_str(col.value_at(row).ok_or_else(missing)?),
            Self::Invalid(arr) => {
                if arr.is_null(row) {
                    Err(missing())
                } else {
                    Err(invalid())
                }
            }
        }
    }
}

enum LabelColumn<'a> {
    Utf8(&'a StringArray),
    LargeUtf8(&'a LargeStringArray),
    Utf8View(&'a StringViewArray),
    Float64(&'a Float64Array),
    Int64(&'a Int64Array),
    UInt64(&'a UInt64Array),
    Int32(&'a Int32Array),
    UInt32(&'a UInt32Array),
    Int16(&'a Int16Array),
    UInt16(&'a UInt16Array),
    Int8(&'a Int8Array),
    UInt8(&'a UInt8Array),
    Boolean(&'a BooleanArray),
    Json(NullableEncoder<'a>),
}

impl<'a> LabelColumn<'a> {
    fn try_new(
        field: &'a FieldRef,
        array: &'a dyn Array,
        options: &'a EncoderOptions,
    ) -> Result<Self, ApiError> {
        Ok(match array.data_type() {
            DataType::Utf8 => Self::Utf8(array.as_any().downcast_ref::<StringArray>().unwrap()),
            DataType::LargeUtf8 => {
                Self::LargeUtf8(array.as_any().downcast_ref::<LargeStringArray>().unwrap())
            }
            DataType::Utf8View => {
                Self::Utf8View(array.as_any().downcast_ref::<StringViewArray>().unwrap())
            }
            DataType::Float64 => {
                Self::Float64(array.as_any().downcast_ref::<Float64Array>().unwrap())
            }
            DataType::Int64 => Self::Int64(array.as_any().downcast_ref::<Int64Array>().unwrap()),
            DataType::UInt64 => Self::UInt64(array.as_any().downcast_ref::<UInt64Array>().unwrap()),
            DataType::Int32 => Self::Int32(array.as_any().downcast_ref::<Int32Array>().unwrap()),
            DataType::UInt32 => Self::UInt32(array.as_any().downcast_ref::<UInt32Array>().unwrap()),
            DataType::Int16 => Self::Int16(array.as_any().downcast_ref::<Int16Array>().unwrap()),
            DataType::UInt16 => Self::UInt16(array.as_any().downcast_ref::<UInt16Array>().unwrap()),
            DataType::Int8 => Self::Int8(array.as_any().downcast_ref::<Int8Array>().unwrap()),
            DataType::UInt8 => Self::UInt8(array.as_any().downcast_ref::<UInt8Array>().unwrap()),
            DataType::Boolean => {
                Self::Boolean(array.as_any().downcast_ref::<BooleanArray>().unwrap())
            }
            _ => Self::Json(
                make_encoder(field, array, options)
                    .map_err(|e| ApiError::execution(e.to_string()))?,
            ),
        })
    }

    #[inline]
    fn value_at(
        &mut self,
        row: usize,
        scratch: &mut Vec<u8>,
    ) -> Result<Option<Cow<'a, str>>, ApiError> {
        match self {
            Self::Utf8(arr) => Ok((!arr.is_null(row))
                .then(|| arr.value(row))
                .filter(|s| !s.is_empty())
                .map(Cow::Borrowed)),
            Self::LargeUtf8(arr) => Ok((!arr.is_null(row))
                .then(|| arr.value(row))
                .filter(|s| !s.is_empty())
                .map(Cow::Borrowed)),
            Self::Utf8View(arr) => Ok((!arr.is_null(row))
                .then(|| arr.value(row))
                .filter(|s| !s.is_empty())
                .map(Cow::Borrowed)),
            Self::Float64(arr) => Ok((!arr.is_null(row))
                .then(|| Number::from_f64(arr.value(row)).map(|n| Cow::Owned(n.to_string())))
                .flatten()),
            Self::Int64(arr) => {
                Ok((!arr.is_null(row)).then(|| Cow::Owned(arr.value(row).to_string())))
            }
            Self::UInt64(arr) => {
                Ok((!arr.is_null(row)).then(|| Cow::Owned(arr.value(row).to_string())))
            }
            Self::Int32(arr) => {
                Ok((!arr.is_null(row)).then(|| Cow::Owned(arr.value(row).to_string())))
            }
            Self::UInt32(arr) => {
                Ok((!arr.is_null(row)).then(|| Cow::Owned(arr.value(row).to_string())))
            }
            Self::Int16(arr) => {
                Ok((!arr.is_null(row)).then(|| Cow::Owned(arr.value(row).to_string())))
            }
            Self::UInt16(arr) => {
                Ok((!arr.is_null(row)).then(|| Cow::Owned(arr.value(row).to_string())))
            }
            Self::Int8(arr) => {
                Ok((!arr.is_null(row)).then(|| Cow::Owned(arr.value(row).to_string())))
            }
            Self::UInt8(arr) => {
                Ok((!arr.is_null(row)).then(|| Cow::Owned(arr.value(row).to_string())))
            }
            Self::Boolean(arr) => Ok((!arr.is_null(row))
                .then(|| Cow::Borrowed(if arr.value(row) { "true" } else { "false" }))),
            Self::Json(encoder) => {
                if encoder.is_null(row) {
                    return Ok(None);
                }
                scratch.clear();
                encoder.encode(row, scratch);
                let value: Value = serde_json::from_slice(scratch)
                    .map_err(|e| ApiError::execution(e.to_string()))?;
                let label = match value {
                    Value::Null => return Ok(None),
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                Ok((!label.is_empty()).then_some(Cow::Owned(label)))
            }
        }
    }
}

fn collect_label_columns<'a>(
    batch: &'a RecordBatch,
    options: &'a EncoderOptions,
) -> Result<Vec<(&'a str, LabelColumn<'a>)>, ApiError> {
    let schema = batch.schema_ref();
    let mut cols = Vec::with_capacity(schema.fields().len());
    for (field, array) in schema.fields().iter().zip(batch.columns()) {
        // `__name__` is always set from `metric_name`, so skip any raw `__name__`
        // column and keep columns sorted by key for canonical hashing/lookup.
        if field.name() == "__name__"
            || !is_label_field(field.name())
            || matches!(field.data_type(), DataType::Null)
        {
            continue;
        }
        cols.push((
            field.name().as_str(),
            LabelColumn::try_new(field, array.as_ref(), options)?,
        ));
    }
    cols.sort_unstable_by_key(|(name, _)| *name);
    Ok(cols)
}

fn is_label_field(key: &str) -> bool {
    !OTEL_METRICS_KNOWN_FIELD_LIST.contains(&key)
        && !key.starts_with("exemplars_")
        && !matches!(
            key,
            "p_timestamp"
                | "p_tags"
                | "p_metadata"
                | "p_user_agent"
                | "p_src_ip"
                | "p_format"
                | "p_format_verified"
        )
}

fn metric_labels_at(
    metric_name: &Option<StrColumn<'_>>,
    label_cols: &mut [(&str, LabelColumn<'_>)],
    row: usize,
    scratch: &mut Vec<u8>,
) -> Result<Labels, ApiError> {
    let name = metric_name
        .as_ref()
        .and_then(|col| col.value_at(row))
        .ok_or_else(|| ApiError::execution("missing metric name"))?;
    let mut labels = Labels::new();
    for (key, col) in label_cols {
        if let Some(label) = col.value_at(row, scratch)? {
            // An absent label and an empty label have the same Prometheus identity.
            labels.insert((*key).to_owned(), label.into_owned());
        }
    }
    labels.insert("__name__".to_owned(), name.to_owned());
    Ok(labels)
}

enum SeriesBucket {
    One(usize),
    Many(Vec<usize>),
}

// Keep the DataFusion file guard alive through the last merge read. Writes
// go through its quota-accounting writer, including on cancellation paths.
struct QuerySpill {
    writer: Box<dyn SpillWriter>,
    reader: std::fs::File,
    _guard: Arc<dyn SpillFile>,
}

impl QuerySpill {
    fn create(manager: &Arc<DiskManager>) -> io::Result<Box<dyn promql::Spill>> {
        let file = manager
            .create_tmp_file("ordering PromQL samples")
            .map_err(io::Error::other)?;
        let reader = std::fs::File::open(
            file.path()
                .ok_or_else(|| io::Error::other("expected local spill storage"))?,
        )?;
        let writer = file.open_writer().map_err(io::Error::other)?;
        Ok(Box::new(Self {
            writer,
            reader,
            _guard: file,
        }))
    }
}

impl Write for QuerySpill {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writer.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl promql::Spill for QuerySpill {
    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_exact_at(&self.reader, dst, offset)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek};
            self.reader.seek(io::SeekFrom::Start(offset))?;
            self.reader.read_exact(dst)
        }
    }
}

/// Groups Arrow rows into Prometheus series by hashing borrowed `(key, value)`
/// label pairs, avoiding per-row `BTreeMap` and `String` allocations on repeat
/// rows and unmatched rows.
#[derive(Default)]
struct GroupedSeries {
    rolling: Option<promql::RollingInput>,
    virtual_series: Vec<bool>,
    expanded: usize,
    bucket_bytes: usize,
    entries: Vec<Series>,
    by_hash: rustc_hash::FxHashMap<u64, SeriesBucket>,
}

impl GroupedSeries {
    fn find(
        &self,
        hash: u64,
        metric_name: &str,
        sorted_labels: &[(&str, Cow<'_, str>)],
    ) -> Option<usize> {
        let bucket = self.by_hash.get(&hash)?;
        match bucket {
            SeriesBucket::One(idx) => {
                labels_eq_borrowed(&self.entries[*idx].labels, metric_name, sorted_labels)
                    .then_some(*idx)
            }
            SeriesBucket::Many(indices) => indices.iter().copied().find(|&idx| {
                labels_eq_borrowed(&self.entries[idx].labels, metric_name, sorted_labels)
            }),
        }
    }

    fn insert(
        &mut self,
        hash: u64,
        metric_name: &str,
        sorted_labels: &[(&str, Cow<'_, str>)],
    ) -> Result<usize, ApiError> {
        if self.entries.len() >= promql::MAX_SERIES {
            return Err(ApiError::execution("series limit exceeded"));
        }
        let mut labels = Labels::new();
        for (k, v) in sorted_labels {
            labels.insert((*k).to_owned(), v.to_string());
        }
        labels.insert("__name__".to_owned(), metric_name.to_owned());
        let idx = self.entries.len();
        self.entries.push(Series {
            labels,
            samples: Vec::new(),
            histograms: Vec::new(),
        });
        match self.by_hash.entry(hash) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(SeriesBucket::One(idx));
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => match slot.get_mut() {
                SeriesBucket::One(existing) => {
                    let prev = *existing;
                    *slot.get_mut() = SeriesBucket::Many(vec![prev, idx]);
                }
                SeriesBucket::Many(vec) => vec.push(idx),
            },
        }
        Ok(idx)
    }
}

#[inline]
fn hash_borrowed_labels(metric_name: &str, sorted_labels: &[(&str, Cow<'_, str>)]) -> u64 {
    let mut hasher = rustc_hash::FxHasher::default();
    hasher.write(metric_name.as_bytes());
    hasher.write_u8(0);
    for (k, v) in sorted_labels {
        hasher.write(k.as_bytes());
        hasher.write_u8(b'=');
        hasher.write(v.as_bytes());
        hasher.write_u8(0);
    }
    hasher.finish()
}

#[inline]
fn labels_eq_borrowed(
    labels: &Labels,
    metric_name: &str,
    sorted_labels: &[(&str, Cow<'_, str>)],
) -> bool {
    // `labels` always contains `"__name__"` plus every non-empty label in `sorted_labels`.
    if labels.len() != sorted_labels.len() + 1 {
        return false;
    }
    if labels.get("__name__").map(String::as_str) != Some(metric_name) {
        return false;
    }
    let mut iter = labels.iter().filter(|(k, _)| k.as_str() != "__name__");
    for (k, v) in sorted_labels {
        let Some((ek, ev)) = iter.next() else {
            return false;
        };
        if ek.as_str() != *k || ev.as_str() != v.as_ref() {
            return false;
        }
    }
    iter.next().is_none()
}

#[cfg(test)]
fn read_series(
    plan: &QueryPlan,
    batches: impl Iterator<Item = Result<RecordBatch, ApiError>>,
    budget: &mut ExecutionBudget,
) -> Result<Vec<Series>, ApiError> {
    let mut grouped = GroupedSeries::default();
    for batch in batches {
        let batch = batch?;
        group_rows(plan, &mut grouped, &batch, budget)?;
    }
    finish_series(grouped, budget)
}

fn group_rows(
    plan: &QueryPlan,
    grouped: &mut GroupedSeries,
    batch: &RecordBatch,
    budget: &mut ExecutionBudget,
) -> Result<(), ApiError> {
    budget.check()?;
    if batch.num_rows() == 0 {
        return Ok(());
    }
    let options = EncoderOptions::default();
    let metric_name = find_str_column(batch, "metric_name");
    let metric_type = find_str_column(batch, "metric_type");
    let aggregation_temporality = find_numeric_column(batch, "aggregation_temporality");
    let data_point_flags = find_numeric_column(batch, "data_point_flags");
    let time_unix_nano = TimestampColumn::try_from_batch(batch, "time_unix_nano")?;
    let data_point_value = find_numeric_column(batch, "data_point_value");
    let mut hist = histogram::Histogram::new(batch, Some(plan));
    let mut label_cols = collect_label_columns(batch, &options)?;
    let mut scratch = Vec::new();
    let mut row_labels: Vec<(&str, Cow<'_, str>)> = Vec::with_capacity(label_cols.len());

    for row in 0..batch.num_rows() {
        budget.check()?;
        let name = metric_name
            .as_ref()
            .and_then(|col| col.value_at(row))
            .ok_or_else(|| ApiError::execution("missing metric name"))?;
        row_labels.clear();
        for (key, col) in &mut label_cols {
            if let Some(label) = col.value_at(row, &mut scratch)? {
                // An absent label and an empty label have the same Prometheus identity.
                row_labels.push((*key, label));
            }
        }
        let mt = metric_type
            .as_ref()
            .and_then(|col| col.value_at(row))
            .unwrap_or("");
        let stale = data_point_flags
            .as_ref()
            .and_then(|col| col.value_at(row))
            .is_some_and(|flags| flags >= 0.0 && ((flags as u64) & 1) != 0);
        let timestamp = || -> Result<i64, ApiError> {
            if !matches!(mt, "gauge" | "sum" | "histogram" | "exponential_histogram") {
                return Err(ApiError::execution("unsupported OTLP metric type"));
            }
            if mt != "gauge"
                && aggregation_temporality
                    .as_ref()
                    .and_then(|col| col.value_at(row))
                    != Some(2.0)
            {
                return Err(ApiError::execution(
                    "sum and histogram metrics require cumulative aggregation temporality",
                ));
            }
            time_unix_nano
                .as_ref()
                .ok_or_else(|| ApiError::execution("missing metric timestamp"))?
                .value_at(row)
        };
        let sample = |value: Option<f64>| -> Result<Sample, ApiError> {
            let timestamp_ms = timestamp()?;
            let value = if stale {
                f64::from_bits(promql::STALE_NAN_BITS)
            } else {
                value.ok_or_else(|| ApiError::execution("metric is missing its numeric value"))?
            };
            Ok(Sample {
                timestamp_ms,
                value,
            })
        };
        if mt == "histogram" {
            if plan
                .selectors()
                .iter()
                .any(|s| s.metric.as_deref() == Some(name) && s.matches_borrowed(name, &row_labels))
            {
                return Err(ApiError::execution(
                    "select a histogram with _count, _sum or _bucket",
                ));
            }
            hist.visit(row, name, stale, |metric, le, value| {
                budget.check()?;
                if let Some(le) = le {
                    // Bound the work of expansion even for filtered-out buckets.
                    let bytes = row_labels.iter().fold(
                        metric.len() + le.len() + size_of::<Sample>(),
                        |n, (k, v)| n.saturating_add(k.len() + v.len()),
                    );
                    grouped.bucket_bytes = grouped.bucket_bytes.saturating_add(bytes);
                    if grouped.bucket_bytes > promql::MAX_SCAN_BYTES {
                        return Err(ApiError::execution(
                            "histogram bucket expansion exceeds 64 MiB",
                        ));
                    }
                    let index = row_labels
                        .binary_search_by_key(&"le", |(k, _)| *k)
                        .err()
                        .ok_or_else(|| {
                            ApiError::execution("histogram has a reserved le attribute")
                        })?;
                    row_labels.insert(index, ("le", Cow::Owned(le)));
                    push_sample(plan, grouped, budget, metric, &row_labels, true, |_| {
                        sample(value).map(LoadedSample::Float)
                    })?;
                    row_labels.remove(index);
                    Ok(())
                } else {
                    push_sample(plan, grouped, budget, metric, &row_labels, true, |_| {
                        sample(value).map(LoadedSample::Float)
                    })
                }
            })?;
        } else {
            push_sample(plan, grouped, budget, name, &row_labels, false, |budget| {
                if mt == "exponential_histogram" && !stale {
                    let timestamp_ms = timestamp()?;
                    return Ok(LoadedSample::Native(promql::HistogramSample {
                        timestamp_ms,
                        histogram: Arc::new(histogram::native(batch, row, budget)?),
                    }));
                }
                sample(data_point_value.as_ref().and_then(|col| col.value_at(row)))
                    .map(LoadedSample::Float)
            })?;
        }
    }
    Ok(())
}

enum LoadedSample {
    Float(Sample),
    Native(promql::HistogramSample),
}

fn push_sample(
    plan: &QueryPlan,
    grouped: &mut GroupedSeries,
    budget: &mut ExecutionBudget,
    name: &str,
    row_labels: &[(&str, Cow<'_, str>)],
    virtual_series: bool,
    sample: impl FnOnce(&mut ExecutionBudget) -> Result<LoadedSample, ApiError>,
) -> Result<(), ApiError> {
    let hash = hash_borrowed_labels(name, row_labels);
    let existing_idx = grouped.find(hash, name, row_labels);
    if existing_idx.is_none()
        && !plan
            .selectors()
            .iter()
            .any(|selector| selector.matches_borrowed(name, row_labels))
    {
        return Ok(());
    }
    let sample = sample(budget)?;
    if matches!(sample, LoadedSample::Native(_))
        && let Some(input) = grouped.rolling.take()
    {
        input.materialize(&mut grouped.entries, budget)?;
    }
    grouped.expanded += 1;
    if grouped.rolling.is_none() && grouped.expanded > promql::MAX_INPUT_SAMPLES {
        return Err(ApiError::execution(
            "input sample limit exceeded after histogram expansion",
        ));
    }
    let idx = if let Some(idx) = existing_idx {
        if grouped.virtual_series[idx] != virtual_series {
            return Err(ApiError::execution(
                "OTLP histogram series collides with a stored metric",
            ));
        }
        idx
    } else {
        // Repeated Arrow views can expand into many owned label sets.
        // Charge new series before cloning any borrowed strings.
        let mut bytes = size_of::<Series>()
            + size_of::<SeriesBucket>()
            + size_of::<u64>()
            + size_of::<(String, String)>()
            + "__name__".len()
            + name.len();
        for (key, value) in row_labels {
            bytes = bytes.saturating_add(size_of::<(String, String)>() + key.len() + value.len());
        }
        budget.charge_state(bytes)?;
        grouped.virtual_series.push(virtual_series);
        grouped.insert(hash, name, row_labels)?
    };
    match sample {
        LoadedSample::Float(sample) => {
            if let Some(input) = &mut grouped.rolling {
                input.push(idx, sample, budget)?;
            } else {
                budget.charge_state(size_of::<Sample>())?;
                grouped.entries[idx].samples.push(sample);
            }
        }
        LoadedSample::Native(point) => {
            budget.charge_state(size_of::<promql::HistogramSample>())?;
            grouped.entries[idx].histograms.push(point);
        }
    }
    Ok(())
}

fn finish_series(
    mut grouped: GroupedSeries,
    budget: &ExecutionBudget,
) -> Result<Vec<Series>, ApiError> {
    budget.check()?;
    grouped
        .entries
        .sort_unstable_by(|a, b| a.labels.cmp(&b.labels));
    for row in &mut grouped.entries {
        let samples = &mut row.samples;
        budget.check()?;
        samples.sort_by_key(|sample| sample.timestamp_ms);
        if samples.windows(2).any(|pair| {
            pair[0].timestamp_ms == pair[1].timestamp_ms
                && pair[0].value.to_bits() != pair[1].value.to_bits()
        }) {
            return Err(ApiError::execution(
                "conflicting samples at the same millisecond in one series",
            ));
        }
        samples.dedup_by_key(|sample| sample.timestamp_ms);
        let native = &mut row.histograms;
        native.sort_unstable_by_key(|h| h.timestamp_ms);
        if native
            .windows(2)
            .any(|w| w[0].timestamp_ms == w[1].timestamp_ms && w[0].histogram != w[1].histogram)
            || native.iter().any(|h| {
                samples
                    .binary_search_by_key(&h.timestamp_ms, |s| s.timestamp_ms)
                    .is_ok()
            })
        {
            return Err(ApiError::execution(
                "conflicting histogram samples at the same millisecond",
            ));
        }
        native.dedup_by_key(|h| h.timestamp_ms);
    }
    Ok(grouped.entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn timeout_cancels_worker_but_keeps_slot_until_exit_and_allows_alerts() {
        let interactive = Arc::new(Semaphore::new(1));
        let alerts = Arc::new(Semaphore::new(1));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let mut worker = Box::pin(run_worker(
            interactive.clone().try_acquire_owned().unwrap(),
            move |budget| {
                started_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                let result = budget.check();
                done_tx
                    .send(matches!(result, Err(promql::PromqlError::Cancelled)))
                    .unwrap();
                Ok(())
            },
        ));
        tokio::select! {
            result = &mut worker => panic!("worker exited early: {result:?}"),
            started = started_rx => started.unwrap(),
        }
        assert!(tokio::time::timeout(Duration::ZERO, worker).await.is_err());
        assert_eq!(interactive.available_permits(), 0);
        run_worker(alerts.try_acquire_owned().unwrap(), |budget| {
            budget.check()?;
            Ok(())
        })
        .await
        .unwrap();
        resume_tx.send(()).unwrap();
        assert!(done_rx.await.unwrap());
        let _permit = tokio::time::timeout(Duration::from_secs(5), interactive.acquire())
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn saturated_preview_admission_preserves_browser_request_capacity() {
        // Use private pools so parallel HTTP/evaluator tests retain capacity.
        let preview = Arc::new(Semaphore::new(PREVIEW_REQUEST_CAPACITY));
        let browser = Arc::new(Semaphore::new(REQUEST_CAPACITY));
        let permits = (0..PREVIEW_REQUEST_CAPACITY)
            .map(|_| admit_preview(&preview).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            admit_preview(&preview).unwrap_err().message,
            "PromQL preview request queue is full"
        );
        let browser_permits = browser
            .try_acquire_many_owned(REQUEST_CAPACITY as u32)
            .unwrap();
        drop((browser_permits, permits));
    }

    #[test]
    fn preview_evaluation_budget_leaves_interactive_and_alert_capacity() {
        let preview = Arc::new(Semaphore::new(PREVIEW_QUERY_CAPACITY));
        let workers = Arc::new(Semaphore::new(QUERY_CAPACITY));
        let alerts = Arc::new(Semaphore::new(ALERT_CAPACITY));
        let previews = preview
            .clone()
            .try_acquire_many_owned(PREVIEW_QUERY_CAPACITY as u32)
            .unwrap();
        assert!(preview.try_acquire_owned().is_err());
        let preview_workers = workers
            .clone()
            .try_acquire_many_owned(PREVIEW_QUERY_CAPACITY as u32)
            .unwrap();
        let browser_workers = workers
            .try_acquire_many_owned((QUERY_CAPACITY - PREVIEW_QUERY_CAPACITY) as u32)
            .unwrap();
        let alerts = alerts
            .try_acquire_many_owned(ALERT_CAPACITY as u32)
            .unwrap();
        drop((alerts, browser_workers, preview_workers, previews));
    }

    #[test]
    fn ingestion_window_bounds_scan_by_delay() {
        const MIN: i64 = 60_000;
        let year = 365 * 24 * 60 * MIN;
        let now = year + 10 * MIN;
        // A 5m alert window on a year-old dataset scans about 2h, not a year.
        assert_eq!(
            ingestion_window(now - 5 * MIN, now, 0, now, 60),
            (now - 65 * MIN, now + 1000)
        );
        // Historical windows stretch only by the delay on each side.
        assert_eq!(
            ingestion_window(10 * MIN, 20 * MIN, 0, now, 60),
            (0, 80 * MIN + 1)
        );
        assert_eq!(
            ingestion_window(100 * MIN, 120 * MIN, 0, now, 60),
            (40 * MIN, 180 * MIN + 1)
        );
        // Zero keeps the full-lifetime scan.
        assert_eq!(
            ingestion_window(now - 5 * MIN, now, 7, now, 0),
            (7, now + 1000)
        );
        // Windows wholly outside the dataset's lifetime stay non-empty.
        let (start, end) = ingestion_window(MIN, 2 * MIN, year, now, 1);
        assert!(start < end);
        let (start, end) = ingestion_window(now + year, now + year, 0, now, 1);
        assert!(start < end);
    }

    #[test]
    fn sample_scan_ending_now_covers_the_current_minute() {
        use crate::utils::time::TimeRange;
        use chrono::TimeZone;

        const MIN: i64 = 60_000;
        let now = Utc.with_ymd_and_hms(2026, 8, 26, 12, 34, 45).unwrap()
            + chrono::Duration::milliseconds(123);
        let now_ms = now.timestamp_millis();
        let next_minute = Utc.with_ymd_and_hms(2026, 8, 26, 12, 35, 0).unwrap();

        // A query over the last five minutes, as instant, range and alert
        // evaluation issue it: by ingestion time with and without a delay
        // bound, and by sample time.
        for (delay_minutes, partitioned_by_sample) in [(60, false), (0, false), (60, true)] {
            let (start, end) = sample_scan_bounds(
                now_ms - 5 * MIN,
                now_ms,
                0,
                now_ms,
                delay_minutes,
                partitioned_by_sample,
            )
            .unwrap();
            assert_eq!(end, next_minute.to_rfc3339());

            // The query API resolves the scan at once, or after waiting for a
            // slot until the minute has rolled over.
            for waited_ms in [0, 400, 20_000] {
                let range = TimeRange::parse_query_time_at(
                    &start,
                    &end,
                    now + chrono::Duration::milliseconds(waited_ms),
                )
                .unwrap();

                assert_eq!(range.end, next_minute, "{start} to {end}");
                assert!(range.contains(now), "{start} to {end}");
                assert!(range.contains(now - chrono::Duration::minutes(5)));
            }
        }
    }

    #[test]
    fn sample_scan_covers_a_window_that_ends_inside_a_past_minute() {
        use crate::utils::time::TimeRange;
        use chrono::TimeZone;

        let now = Utc.with_ymd_and_hms(2026, 8, 26, 12, 25, 0).unwrap();
        // An instant query at 12:20:30 with a five-minute lookback, on a
        // dataset partitioned by sample time.
        let evaluated = Utc.with_ymd_and_hms(2026, 8, 26, 12, 20, 30).unwrap();
        let from = evaluated - chrono::Duration::minutes(5);

        let (start, end) = sample_scan_bounds(
            from.timestamp_millis(),
            evaluated.timestamp_millis(),
            0,
            now.timestamp_millis(),
            60,
            true,
        )
        .unwrap();
        let range = TimeRange::parse_query_time_at(&start, &end, now).unwrap();

        // Every sample the evaluator may read, up to the evaluation instant.
        assert!(range.contains(from));
        assert!(range.contains(evaluated));
        assert_eq!(
            range.end,
            Utc.with_ymd_and_hms(2026, 8, 26, 12, 21, 0).unwrap()
        );
    }

    #[test]
    fn alert_expression_contract_rejects_scalar_matrix_and_unsupported_work() {
        for query in [
            "up",
            "sum by (host) (up)",
            "rate(requests_total[5m])",
            "rate(requests_total[5m] offset 1h)",
            "up @ end()",
            "vector(1)",
            "quantile(0.95, up)",
            r#"count_values("v", up)"#,
            "quantile_over_time(0.95, up[5m])",
            "stddev_over_time(up[5m])",
            "stdvar_over_time(up[5m])",
            "absent(up)",
            "histogram_avg(up)",
            "histogram_fraction(0, 1, sum(rate(up[1m])))",
            "max_over_time(sum by (host) (up)[30m:1m])",
            r#"label_join(up, "route", "/", "job", "host")"#,
            r#"label_replace(up, "target", "$1", "host", "(.*)")"#,
            "up unless on (job) maintenance",
            "up / on (host) group_left(zone) quota",
            "quota > bool on (host) group_right(zone) up",
            r#"absent_over_time(up{job="api"}[5m])"#,
            "clamp(predict_linear(up[5m], 60), 0, 1)",
        ] {
            assert!(validate_alert_expression(query).is_ok(), "{query}");
        }
        for query in [
            "1",
            "scalar(up)",
            "up[5m]",
            "up[32d]",
            "max_over_time(up[32d:1h])",
            "histogram_stddev(up)",
        ] {
            assert!(validate_alert_expression(query).is_err(), "{query}");
        }
    }

    #[test]
    fn alerts_require_numeric_histogram_results() {
        let series = Series {
            labels: Labels::from([("__name__".into(), "latency".into())]),
            samples: vec![],
            histograms: vec![promql::HistogramSample {
                timestamp_ms: 1000,
                histogram: Arc::new(
                    promql::NativeHistogram::from_otlp(
                        0,
                        0.,
                        0.,
                        2.,
                        Some(3.),
                        (0, &[2.]),
                        (0, &[]),
                    )
                    .unwrap(),
                ),
            }],
        };
        let query = |expr| {
            let plan = QueryPlan::parse(expr).unwrap();
            alert_vector(
                promql::evaluate(&plan, std::slice::from_ref(&series), 1000).unwrap(),
                false,
            )
        };
        assert!(query("latency").is_err());
        let vector = promql::evaluate(
            &QueryPlan::parse("latency").unwrap(),
            std::slice::from_ref(&series),
            1000,
        )
        .unwrap();
        assert_eq!(alert_vector(vector, true).unwrap()[0].1, 1.0);
        assert_eq!(
            query("histogram_avg(latency)").unwrap(),
            vec![(Labels::new(), 1.5)]
        );
    }

    #[test]
    fn alert_values_preserve_labels_and_empty_is_not_zero() {
        let plan = QueryPlan::parse("up").unwrap();
        let empty = promql::evaluate(&plan, &[], 1000).unwrap();
        assert!(alert_vector(empty, false).unwrap().is_empty());
        let labels = BTreeMap::from([("host".to_owned(), "one".to_owned())]);
        for value in [0.0, 12.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let vector = promql::QueryValue::Vector(vec![promql::InstantSample {
                histogram: None,
                labels: labels.clone(),
                sample: Sample {
                    timestamp_ms: 1000,
                    value,
                },
            }]);
            assert_eq!(
                alert_vector(vector.clone(), true).unwrap()[0].1,
                if value.is_finite() { value } else { 1.0 }
            );
            let result = alert_vector(vector, false);
            if value.is_finite() {
                assert_eq!(result.unwrap(), vec![(labels.clone(), value)]);
            } else {
                assert!(result.is_err());
            }
        }
    }
    use crate::utils::arrow::record_batches_to_json;
    use actix_web::test::TestRequest;
    use arrow_array::NullArray;
    use serde_json::Map;

    fn batches_to_series(
        plan: &QueryPlan,
        batches: &[RecordBatch],
    ) -> Result<Vec<Series>, ApiError> {
        let mut budget = ExecutionBudget::default();
        let mut grouped = GroupedSeries::default();
        for batch in batches {
            group_rows(plan, &mut grouped, batch, &mut budget)?;
        }
        finish_series(grouped, &budget)
    }

    fn metric_batch(
        metric_name: &str,
        metric_type: &str,
        aggregation_temporality: Option<i64>,
        time: &str,
        value: f64,
    ) -> RecordBatch {
        let mut cols: Vec<(&str, ArrayRef)> = vec![
            (
                "metric_name",
                Arc::new(StringArray::from(vec![metric_name])) as ArrayRef,
            ),
            (
                "metric_type",
                Arc::new(StringArray::from(vec![metric_type])) as ArrayRef,
            ),
            (
                "time_unix_nano",
                Arc::new(StringArray::from(vec![time])) as ArrayRef,
            ),
            (
                "data_point_value",
                Arc::new(Float64Array::from(vec![value])) as ArrayRef,
            ),
            (
                "p_timestamp",
                Arc::new(StringArray::from(vec!["ignored"])) as ArrayRef,
            ),
            ("job", Arc::new(StringArray::from(vec!["test"])) as ArrayRef),
            ("empty", Arc::new(StringArray::from(vec![""])) as ArrayRef),
            (
                "__series_hash_u64",
                Arc::new(UInt64Array::from(vec![123])) as ArrayRef,
            ),
        ];
        if let Some(temp) = aggregation_temporality {
            cols.push((
                "aggregation_temporality",
                Arc::new(Int64Array::from(vec![temp])) as ArrayRef,
            ));
        }
        RecordBatch::try_from_iter(cols).unwrap()
    }

    fn histogram_batch(temporality: i64, bounds: Vec<f64>, counts: Vec<i64>) -> RecordBatch {
        use arrow_array::{
            ListArray,
            types::{Float64Type, Int64Type},
        };
        let base = metric_batch(
            "duration",
            "histogram",
            Some(temporality),
            "2026-01-01T00:00:00Z",
            0.,
        );
        let mut cols: Vec<(&str, ArrayRef)> = base
            .schema_ref()
            .fields()
            .iter()
            .zip(base.columns())
            .map(|(field, array)| (field.name().as_str(), array.clone()))
            .collect();
        cols.extend([
            (
                "data_point_count",
                Arc::new(Int64Array::from(vec![100])) as ArrayRef,
            ),
            (
                "data_point_sum",
                Arc::new(Float64Array::from(vec![120.])) as ArrayRef,
            ),
            (
                "data_point_explicit_bounds",
                Arc::new(ListArray::from_iter_primitive::<Float64Type, _, _>([Some(
                    bounds.into_iter().map(Some),
                )])) as ArrayRef,
            ),
            (
                "data_point_bucket_counts",
                Arc::new(ListArray::from_iter_primitive::<Int64Type, _, _>([Some(
                    counts.into_iter().map(Some),
                )])) as ArrayRef,
            ),
        ]);
        RecordBatch::try_from_iter(cols).unwrap()
    }

    #[test]
    fn cumulative_histograms_share_discovery_and_query_names() {
        let batches = [histogram_batch(2, vec![1., 2.], vec![20, 75, 5])];
        let budget = ExecutionBudget::default();
        let names = discover_labels(&batches, &[], Some("__name__"), &budget).unwrap();
        assert_eq!(
            names,
            BTreeSet::from([
                "duration_bucket".into(),
                "duration_count".into(),
                "duration_sum".into()
            ])
        );
        let plan = QueryPlan::parse("duration_bucket").unwrap();
        assert_eq!(
            discover_labels(&batches, std::slice::from_ref(&plan), Some("le"), &budget).unwrap(),
            BTreeSet::from(["1.0".into(), "2.0".into(), "+Inf".into()])
        );
        let buckets = batches_to_series(&plan, &batches).unwrap();
        assert_eq!(buckets.len(), 3);
        for (row, (le, count)) in buckets
            .iter()
            .zip([("+Inf", 100.), ("1.0", 20.), ("2.0", 95.)])
        {
            assert_eq!(row.labels["le"], le);
            assert_eq!(row.samples[0].value, count);
        }
        for (query, expected) in [
            ("duration_count", 100.),
            (r#"{__name__="duration_sum"}"#, 120.),
            (r#"duration_bucket{le="2.0"}"#, 95.),
        ] {
            let result = batches_to_series(&QueryPlan::parse(query).unwrap(), &batches).unwrap();
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].samples[0].value, expected);
        }
        let count_plan = QueryPlan::parse("rate(duration_count[15s])").unwrap();
        assert!(!histogram::projection(&count_plan).contains(&histogram::BOUNDS));
        let sql = scan_predicate(
            &count_plan,
            batches[0].schema_ref(),
            0,
            10,
            BatchPurpose::Query(None),
        )
        .unwrap()
        .unwrap()
        .2;
        assert!(sql.contains("'duration_count'") && sql.contains("'duration'"));
    }

    #[test]
    fn histogram_visits_only_requested_suffixes_and_keeps_stale_sums() {
        let batch = histogram_batch(2, vec![1.], vec![25, 75]);
        let visit = |batch: &RecordBatch, query: &str, stale| {
            let plan = QueryPlan::parse(query).unwrap();
            let mut names = Vec::new();
            histogram::Histogram::new(batch, Some(&plan))
                .visit(0, "duration", stale, |name, _, _| {
                    names.push(name.to_owned());
                    Ok(())
                })
                .unwrap();
            names
        };
        assert_eq!(visit(&batch, "duration_count", false), ["duration_count"]);
        assert_eq!(visit(&batch, "duration_sum", false), ["duration_sum"]);
        assert_eq!(
            visit(&batch, "duration_bucket", false),
            ["duration_bucket", "duration_bucket"]
        );
        assert_eq!(
            visit(&batch, "duration_sum / duration_count", false),
            ["duration_count", "duration_sum"]
        );
        assert_eq!(
            visit(&batch, r#"{__name__=~"duration_.+"}"#, false),
            [
                "duration_count",
                "duration_sum",
                "duration_bucket",
                "duration_bucket"
            ]
        );

        let count_only = batch
            .project(&[batch.schema_ref().index_of("data_point_count").unwrap()])
            .unwrap();
        assert!(visit(&count_only, "duration_sum", false).is_empty());
        assert_eq!(visit(&count_only, "duration_sum", true), ["duration_sum"]);
    }

    #[test]
    fn histograms_reject_collisions_delta_and_malformed_buckets() {
        let count = QueryPlan::parse("duration_count").unwrap();
        let buckets = QueryPlan::parse("duration_bucket").unwrap();
        for batch in [
            histogram_batch(1, vec![1., 2.], vec![20, 75, 5]),
            histogram_batch(2, vec![1., 1.], vec![20, 75, 5]),
            histogram_batch(2, vec![1., 2.], vec![20, 80]),
            histogram_batch(2, vec![1., 2.], vec![20, 70, 5]),
            histogram_batch(2, vec![1., 2.], vec![-1, 96, 5]),
        ] {
            assert!(batches_to_series(&buckets, &[batch]).is_err());
        }
        let raw = metric_batch(
            "duration_count",
            "gauge",
            None,
            "2026-01-01T00:00:00Z",
            100.,
        );
        let hist = histogram_batch(2, vec![1., 2.], vec![20, 75, 5]);
        assert!(batches_to_series(&count, std::slice::from_ref(&raw)).is_ok());
        for batches in [[raw.clone(), hist.clone()], [hist, raw]] {
            assert!(
                batches_to_series(&count, &batches)
                    .unwrap_err()
                    .message
                    .contains("collides")
            );
        }
        assert!(
            alert_query_plan("histogram_quantile(0.99,sum by(le)(rate(duration_bucket[5m])))")
                .is_ok()
        );
    }

    fn test_stream(
        batches: impl futures::Stream<Item = datafusion::error::Result<RecordBatch>> + Send + 'static,
    ) -> Option<SendableRecordBatchStream> {
        let schema = metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 1.).schema();
        Some(Box::pin(
            datafusion::physical_plan::stream::RecordBatchStreamAdapter::new(schema, batches),
        ))
    }

    #[test]
    fn rolling_limits_keep_other_plans_and_individual_batches_bounded() {
        let query = |expr| ScanLimits::query(&QueryPlan::parse(expr).unwrap());
        let rolling = query("topk(5,sum by (bucket)(rate(requests[15s])))");
        assert_eq!(rolling.rows_left, promql::MAX_ROLLING_SAMPLES);
        assert!(rolling.bytes_left > promql::MAX_SCAN_BYTES);
        assert_eq!(rolling.max_bytes, promql::MAX_SCAN_BYTES);
        for expr in [
            "requests",
            "increase(requests[15s])",
            "rate(requests[15s]) + 1",
            "rate({__name__=~\".+\"}[15s])",
            "topk by (job) (5, rate(requests[15s]))",
        ] {
            let ordinary = query(expr);
            assert_eq!(ordinary.rows_left, promql::MAX_INPUT_SAMPLES);
            assert_eq!(ordinary.bytes_left, promql::MAX_SCAN_BYTES);
        }
    }

    #[test]
    fn rolling_spill_obeys_datafusion_quota_and_releases_file_on_cancel() {
        let manager = Arc::new(
            DiskManager::builder()
                .with_max_temp_directory_size(16 * 1024 * 1024)
                .build()
                .unwrap(),
        );
        let disk = manager.clone();
        let (mut budget, cancel) = ExecutionBudget::cancellable();
        let mut input = promql::RollingInput::new(move || QuerySpill::create(&disk));
        for timestamp_ms in 0..=1_048_576 {
            input
                .push(
                    0,
                    Sample {
                        timestamp_ms,
                        value: timestamp_ms as f64,
                    },
                    &mut budget,
                )
                .unwrap();
        }
        assert_eq!(manager.used_disk_space(), input.spilled_bytes());
        assert_eq!(manager.spilling_progress().active_files_count, 1);
        {
            let mut other = QuerySpill::create(&manager).unwrap();
            assert!(other.write_all(&[1]).is_err());
        }
        drop(cancel);
        let plan = QueryPlan::parse("rate(requests[1m])").unwrap();
        let result = plan.rolling().unwrap().evaluate(
            input,
            vec![Labels::from([("__name__".into(), "requests".into())])],
            0,
            1_048_576,
            None,
            &mut budget,
        );
        assert!(matches!(result, Err(promql::PromqlError::Cancelled)));
        assert_eq!(manager.used_disk_space(), 0);
        assert_eq!(manager.spilling_progress().active_files_count, 0);
        for dir in manager.temp_dir_paths() {
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn streamed_groups_recheck_matchers_and_resolve_cross_batch_duplicates() {
        let first = metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 1.);
        let last = metric_batch("up", "gauge", None, "2026-01-01T00:00:10Z", 2.);
        let ignored = metric_batch("other", "gauge", None, "2026-01-01T00:00:00Z", 5.);
        let conflict = metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 3.);
        let scan = |batches: Vec<RecordBatch>, limit| {
            let stream = test_stream(futures::stream::iter(batches.into_iter().map(Ok)));
            let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
            run_scan(
                permit,
                stream,
                ScanLimits::new(limit, promql::MAX_SCAN_BYTES),
                |batches, budget| {
                    let plan = QueryPlan::parse(r#"{__name__=~"u[p]",job!="other"}"#).unwrap();
                    read_series(&plan, batches, budget)
                },
            )
        };
        let rows = scan(vec![last, first.clone(), ignored, first.clone()], 4)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].samples.iter().map(|s| s.value).collect::<Vec<_>>(),
            [1., 2.]
        );
        let err = scan(vec![first.clone(), conflict], 2).await.unwrap_err();
        assert!(err.message.contains("conflicting samples"));
        let err = scan(vec![first.clone(), first], 1).await.unwrap_err();
        assert!(err.message.contains("input sample/series limit"));
    }

    #[tokio::test]
    async fn stream_error_and_cancellation_never_finish_a_partial_scan() {
        let workers = Arc::new(Semaphore::new(1));
        let batch = metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 1.);
        let stream = test_stream(futures::stream::iter([
            Ok(batch.clone()),
            Err(datafusion::error::DataFusionError::Execution(
                "late scan error".into(),
            )),
        ]));
        let drain = |batches: Scan, _: &mut ExecutionBudget| {
            for batch in batches {
                batch?;
            }
            panic!("unexpected clean end of scan")
        };
        let result: Result<(), _> = run_scan(
            workers.clone().acquire_owned().await.unwrap(),
            stream,
            ScanLimits::new(2, promql::MAX_SCAN_BYTES),
            drain,
        )
        .await;
        assert!(result.unwrap_err().message.contains("late scan error"));
        let (started, ready) = tokio::sync::oneshot::channel();
        let pending = futures::stream::once(async move {
            started.send(()).unwrap();
            Ok(batch)
        })
        .chain(futures::stream::pending());
        let mut task = Box::pin(run_scan(
            workers.clone().acquire_owned().await.unwrap(),
            test_stream(pending),
            ScanLimits::new(2, promql::MAX_SCAN_BYTES),
            drain,
        ));
        tokio::select! {
            res = &mut task => panic!("scan returned early {res:?}"),
            res = ready => res.unwrap(),
        }
        drop(task);
        let _permit = tokio::time::timeout(Duration::from_secs(5), workers.acquire())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn scan_reserves_capacity_before_polling_another_batch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = polls.clone();
        let batch = metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 1.);
        let source = futures::stream::iter([Ok(batch.clone()), Ok(batch)]).inspect(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
        });
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let mut scan = Box::pin(run_scan(
            permit,
            test_stream(source),
            ScanLimits::new(2, promql::MAX_SCAN_BYTES),
            move |batches, _| {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                batches
                    .map(|batch| batch.map(|b| b.num_rows()))
                    .sum::<Result<usize, ApiError>>()
            },
        ));
        tokio::select! {
            res = &mut scan => panic!("scan returned early {res:?}"),
            res = ready => res.unwrap(),
        }
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        resume.send(()).unwrap();
        assert_eq!(scan.await.unwrap(), 2);
    }

    #[test]
    fn exact_otlp_names_and_text_labels_are_scoped_to_their_selector_window() {
        let schema = metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 1.).schema();
        let predicate = |query: &str| {
            scan_predicate(
                &QueryPlan::parse(query).unwrap(),
                &schema,
                600_000,
                660_000,
                BatchPurpose::Query(Some(60_000)),
            )
            .unwrap()
        };
        for query in ["up", r#"{__name__="up"}"#, r#"{"up"}"#] {
            assert_eq!(
                predicate(query).unwrap().2,
                format!(
                    r#"({} AND "metric_name" = 'up')"#,
                    sample_predicate(300_001, 660_000)
                )
            );
        }
        let (from, through, sql) = predicate(r#"{__name__="system.cpu.time",job="it's"} @ start() offset 1m + {job=~"api.*"} offset -1m"#).unwrap();
        assert_eq!((from, through), (240_001, 720_000));
        assert_eq!(
            sql,
            format!(
                r#"({} AND "metric_name" = 'system.cpu.time' AND "job" = 'it''s') OR ({})"#,
                sample_predicate(240_001, 540_000),
                sample_predicate(360_001, 720_000)
            )
        );
        for query in [
            r#"{__name__=~"up|down"}"#,
            r#"{job=~"api.*",empty="",absent="",__series_hash_u64="123"}"#,
        ] {
            assert_eq!(
                predicate(query).unwrap().2,
                format!("({})", sample_predicate(300_001, 660_000))
            );
        }
        assert!(predicate("vector(1)").is_none());
        assert!(predicate("up @ 0 offset 1s").is_none());
        assert_eq!(predicate("rate(up[1m] @ end())").unwrap().0, 600_001);
    }

    fn discover_labels(
        batches: &[RecordBatch],
        selectors: &[QueryPlan],
        name: Option<&str>,
        budget: &ExecutionBudget,
    ) -> Result<BTreeSet<String>, ApiError> {
        discover_label_stream(batches.iter().cloned().map(Ok), selectors, name, budget)
    }

    #[test]
    fn dataset_alias_and_conflicts_are_validated() {
        let req = TestRequest::with_uri("/?stream=metrics").to_http_request();
        let params = parameters(&req, None).unwrap();
        assert_eq!(dataset_from_request(&req, &params).unwrap(), "metrics");
        let conflict = TestRequest::default()
            .insert_header(("x-p-stream", "other"))
            .to_http_request();
        assert!(dataset_from_request(&conflict, &params).is_err());
        assert!(dataset_from_request(&req, &HashMap::new()).is_err());
    }

    #[test]
    fn metadata_selectors_and_label_discovery_are_scoped() {
        let req =
            TestRequest::with_uri("/?stream=metrics&limit=1000&match%5B%5D=up&match%5B%5D=down")
                .to_http_request();
        let (params, selectors) = metadata_parameters(&req).unwrap();
        assert_eq!(params["limit"], "1000");
        for modifier in ["offset%201m", "%40%20end()"] {
            let request =
                TestRequest::with_uri(&format!("/?match%5B%5D=up%20{modifier}")).to_http_request();
            assert!(metadata_parameters(&request).is_err());
        }
        assert_eq!(selectors.len(), 2);
        let gauge = metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 1.0);
        let histogram = metric_batch("hidden", "histogram", None, "2026-01-01T00:00:00Z", 1.0);
        let names = discover_labels(
            &[gauge.clone(), histogram],
            &selectors,
            Some("__name__"),
            &ExecutionBudget::default(),
        )
        .unwrap();
        assert_eq!(names, BTreeSet::from(["up".to_owned()]));
        let labels = discover_labels(
            std::slice::from_ref(&gauge),
            &[],
            None,
            &ExecutionBudget::default(),
        )
        .unwrap();
        assert_eq!(
            labels,
            BTreeSet::from(["__name__".to_owned(), "job".to_owned()])
        );
        let excluded = QueryPlan::parse("up{job=\"other\"}").unwrap();
        assert!(
            discover_labels(
                &[gauge],
                &[excluded],
                Some("job"),
                &ExecutionBudget::default()
            )
            .unwrap()
            .is_empty()
        );
        for uri in ["/?match%5B%5D=sum(up)", "/?limit=1&limit=2", "/?unknown=1"] {
            assert!(metadata_parameters(&TestRequest::with_uri(uri).to_http_request()).is_err());
        }
    }

    #[test]
    fn times_are_validated_and_millisecond_precision() {
        assert_eq!(timestamp_ms("1.234").unwrap(), 1234);
        assert_eq!(timestamp_ms("1970-01-01T00:00:01.234Z").unwrap(), 1234);
        for invalid in ["NaN", "inf", "-1", "1e30", "tomorrow"] {
            assert!(timestamp_ms(invalid).is_err());
        }
        assert_eq!(duration_ms("1m30s").unwrap(), 90_000);
        for invalid in ["0", "-1", "NaN", "0.0001", "32d"] {
            assert!(duration_ms(invalid).is_err());
        }
    }

    #[test]
    fn form_and_query_duplicates_are_rejected() {
        let req = TestRequest::with_uri("/?query=up")
            .insert_header(("content-type", "application/x-www-form-urlencoded"))
            .to_http_request();
        assert!(parameters(&req, Some(b"query=down")).is_err());
        assert_eq!(parameters(&req, Some(b"time=1")).unwrap()["time"], "1");
    }

    #[test]
    fn series_identity_timestamps_and_duplicate_conflicts() {
        let plan = QueryPlan::parse("up").unwrap();
        let batches = vec![
            metric_batch("up", "gauge", None, "2026-01-01T00:00:00.123Z", 1.0),
            metric_batch("up", "gauge", None, "2026-01-01T00:00:00.123", 1.0),
        ];
        let series = batches_to_series(&plan, &batches).unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].samples.len(), 1);
        assert_eq!(series[0].labels.len(), 2);
        assert!(
            batches_to_series(
                &plan,
                &[
                    metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 1.0),
                    metric_batch("up", "gauge", None, "2026-01-01T00:00:00Z", 2.0),
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn unsupported_metric_types_are_not_silently_skipped() {
        let plan = QueryPlan::parse("up").unwrap();
        let histogram = metric_batch("up", "histogram", None, "2026-01-01T00:00:00Z", 1.0);
        assert!(batches_to_series(&plan, &[histogram]).is_err());
        let delta = metric_batch("up", "sum", Some(1), "2026-01-01T00:00:00Z", 1.0);
        assert!(batches_to_series(&plan, &[delta]).is_err());
    }

    fn legacy_metric_labels(row: &Map<String, Value>) -> Labels {
        let name = row.get("metric_name").and_then(Value::as_str).unwrap();
        let mut labels = Labels::new();
        for (key, value) in row {
            if !is_label_field(key) || value.is_null() {
                continue;
            }
            let label = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if !label.is_empty() {
                labels.insert(key.clone(), label);
            }
        }
        labels.insert("__name__".to_owned(), name.to_owned());
        labels
    }

    #[test]
    fn direct_arrow_promql_matches_legacy_label_stringification_and_timestamps() {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "metric_name",
                Arc::new(StringViewArray::from(vec![
                    "http_requests",
                    "http_requests",
                ])) as ArrayRef,
            ),
            (
                "metric_type",
                Arc::new(LargeStringArray::from(vec!["sum", "gauge"])) as ArrayRef,
            ),
            (
                "aggregation_temporality",
                Arc::new(Int64Array::from(vec![Some(2), None])) as ArrayRef,
            ),
            (
                "time_unix_nano",
                Arc::new(TimestampNanosecondArray::from(vec![
                    1_767_225_600_123_000_000,
                    1_767_225_660_456_000_000,
                ])) as ArrayRef,
            ),
            (
                "data_point_value",
                Arc::new(Float64Array::from(vec![10.5, 20.0])) as ArrayRef,
            ),
            (
                "lbl_utf8",
                Arc::new(StringArray::from(vec![Some("api"), Some("")])) as ArrayRef,
            ),
            (
                "lbl_large",
                Arc::new(LargeStringArray::from(vec![Some("us-east"), None])) as ArrayRef,
            ),
            (
                "lbl_view",
                Arc::new(StringViewArray::from(vec![
                    Some("long-string-for-view-column"),
                    Some("short"),
                ])) as ArrayRef,
            ),
            (
                "lbl_f64",
                Arc::new(Float64Array::from(vec![Some(1.0), Some(f64::NAN)])) as ArrayRef,
            ),
            (
                "lbl_neg_zero",
                Arc::new(Float64Array::from(vec![Some(-0.0), Some(2.5)])) as ArrayRef,
            ),
            (
                "lbl_i64",
                Arc::new(Int64Array::from(vec![Some(-42), None])) as ArrayRef,
            ),
            (
                "lbl_u64",
                Arc::new(UInt64Array::from(vec![Some(9001), Some(0)])) as ArrayRef,
            ),
            (
                "lbl_bool",
                Arc::new(BooleanArray::from(vec![Some(true), Some(false)])) as ArrayRef,
            ),
            ("lbl_null", Arc::new(NullArray::new(2)) as ArrayRef),
            (
                "lbl_ts",
                Arc::new(TimestampMillisecondArray::from(vec![
                    Some(1_767_225_600_000),
                    None,
                ])) as ArrayRef,
            ),
        ])
        .unwrap();

        let json_rows = record_batches_to_json(std::slice::from_ref(&batch)).unwrap();
        let expected_labels: Vec<Labels> = json_rows.iter().map(legacy_metric_labels).collect();

        let plan = QueryPlan::parse("http_requests").unwrap();
        let series = batches_to_series(&plan, std::slice::from_ref(&batch)).unwrap();
        let actual_labels: Vec<Labels> = series.iter().map(|s| s.labels.clone()).collect();
        let mut sorted_expected = expected_labels.clone();
        sorted_expected.sort();
        assert_eq!(actual_labels, sorted_expected);

        // Verify Float64 label formatting specifically matches serde_json Value::to_string()
        assert_eq!(
            expected_labels[0].get("lbl_f64").map(String::as_str),
            Some("1.0")
        );
        assert_eq!(
            expected_labels[0].get("lbl_neg_zero").map(String::as_str),
            Some("-0.0")
        );
        assert!(!expected_labels[1].contains_key("lbl_f64"));

        // Verify timestamps in milliseconds
        let mut by_labels: BTreeMap<Labels, Vec<Sample>> = BTreeMap::new();
        for s in series {
            by_labels.insert(s.labels, s.samples);
        }
        assert_eq!(
            by_labels[&expected_labels[0]][0].timestamp_ms,
            1_767_225_600_123
        );
        assert_eq!(
            by_labels[&expected_labels[1]][0].timestamp_ms,
            1_767_225_660_456
        );

        // Verify discover_labels agrees with legacy labels
        let expected_keys: BTreeSet<String> = expected_labels
            .iter()
            .flat_map(|l| l.keys().cloned())
            .collect();
        assert_eq!(
            discover_labels(
                std::slice::from_ref(&batch),
                &[],
                None,
                &ExecutionBudget::default()
            )
            .unwrap(),
            expected_keys
        );
        let expected_u64_vals: BTreeSet<String> = expected_labels
            .iter()
            .filter_map(|l| l.get("lbl_u64").cloned())
            .collect();
        assert_eq!(
            discover_labels(&[batch], &[], Some("lbl_u64"), &ExecutionBudget::default()).unwrap(),
            expected_u64_vals
        );
    }

    #[test]
    fn projection_keeps_labels_and_requested_columns_only() {
        use arrow_schema::{DataType, Field, Schema};
        let schema = Schema::new(
            [
                "metric_name",
                "metric_description",
                "exemplars",
                "data_point_bucket_counts",
                "p_timestamp",
                "job",
                "data_point_value",
            ]
            .map(|name| Field::new(name, DataType::Utf8, true))
            .to_vec(),
        );
        assert_eq!(
            label_projection(&schema, &["metric_name", "data_point_value", "absent"]),
            "\"metric_name\", \"job\", \"data_point_value\""
        );
    }

    #[test]
    fn sql_literals_and_identifiers_are_escaped() {
        assert_eq!(sql_string("it's"), "'it''s'");
        assert_eq!(sql_ident("a\"b"), "\"a\"\"b\"");
    }

    fn admit_batches(
        mut batches: Vec<RecordBatch>,
        rows: usize,
        bytes: usize,
        budget: &ExecutionBudget,
    ) -> Result<Vec<RecordBatch>, ApiError> {
        let mut limits = ScanLimits::new(rows, bytes);
        for batch in &mut batches {
            budget.check()?;
            limits.admit(batch)?;
        }
        Ok(batches)
    }

    #[test]
    fn inline_views_bill_metadata_and_slices_can_retain_external_data() {
        let inline = StringViewArray::from(vec![Some("0123456789ab"), None, Some("")]);
        assert!(inline.data_buffers().is_empty());
        assert_eq!(
            byte_view_logical_memory_size(&inline),
            size_of::<StringViewArray>() + 3 * size_of::<u128>() + 1
        );
        let binary = BinaryViewArray::from(vec![b"short".as_slice(), b""]);
        assert!(binary.data_buffers().is_empty());
        assert_eq!(
            byte_view_logical_memory_size(&binary),
            size_of::<BinaryViewArray>() + 2 * size_of::<u128>()
        );

        let long = "x".repeat(8192);
        let mixed = StringViewArray::from(vec!["short", &long]);
        assert_eq!(byte_view_live_data(&mixed), long.len());
        let slice = mixed.slice(0, 1);
        assert!(!slice.data_buffers().is_empty());
        assert_eq!(byte_view_live_data(&slice), 0);
        let compact = compact_byte_view_array(&slice).unwrap().unwrap();
        let compact = compact.as_any().downcast_ref::<StringViewArray>().unwrap();
        assert_eq!(compact.value(0), "short");
        assert!(compact.data_buffers().is_empty());
    }

    #[test]
    fn admit_batches_compacts_sliced_view_arrays_and_rejects_oversized_inputs() {
        const TEST_LIMIT: usize = 64 * 1024; // 64 KiB for fast, deterministic unit tests

        // 1. Multiple selective slices from a single large StringViewArray backing buffer.
        let large_values: Vec<String> = (0..1024)
            .map(|i| format!("long-label-value-{i:04}-{}", "x".repeat(64)))
            .collect();
        let big_view = Arc::new(StringViewArray::from(large_values)) as ArrayRef;
        let big_batch = RecordBatch::try_from_iter(vec![("label", big_view)]).unwrap();
        let shared_slices: Vec<RecordBatch> = (0..20).map(|i| big_batch.slice(i * 10, 2)).collect();
        let raw_shared: usize = shared_slices
            .iter()
            .map(RecordBatch::get_array_memory_size)
            .sum();
        assert!(
            raw_shared > TEST_LIMIT,
            "fixture raw size {raw_shared} must exceed test limit {TEST_LIMIT}"
        );
        let admitted =
            admit_batches(shared_slices, 1000, TEST_LIMIT, &ExecutionBudget::default()).unwrap();
        assert_eq!(admitted.len(), 20);
        let compacted_bytes: usize = admitted
            .iter()
            .map(RecordBatch::get_array_memory_size)
            .sum();
        assert!(
            compacted_bytes <= TEST_LIMIT,
            "compacted size {compacted_bytes} should be under {TEST_LIMIT}"
        );
        let first_col = admitted[0]
            .column(0)
            .as_any()
            .downcast_ref::<StringViewArray>()
            .unwrap();
        assert_eq!(
            first_col.value(0),
            format!("long-label-value-0000-{}", "x".repeat(64))
        );

        // 2. Selective slices from distinct large StringViewArray buffers (simulating
        //    many Parquet row groups where each retains a full backing buffer).
        let distinct_slices: Vec<RecordBatch> = (0..8)
            .map(|g| {
                let vals: Vec<String> = (0..256)
                    .map(|i| format!("group-{g:02}-row-{i:03}-{}", "y".repeat(64)))
                    .collect();
                let batch = RecordBatch::try_from_iter(vec![(
                    "label",
                    Arc::new(StringViewArray::from(vals)) as ArrayRef,
                )])
                .unwrap();
                batch.slice(0, 2)
            })
            .collect();
        let raw_distinct: usize = distinct_slices
            .iter()
            .map(RecordBatch::get_array_memory_size)
            .sum();
        assert!(raw_distinct > TEST_LIMIT);
        let admitted_distinct = admit_batches(
            distinct_slices,
            1000,
            TEST_LIMIT,
            &ExecutionBudget::default(),
        )
        .unwrap();
        assert_eq!(admitted_distinct.len(), 8);
        assert!(
            admitted_distinct
                .iter()
                .map(RecordBatch::get_array_memory_size)
                .sum::<usize>()
                <= TEST_LIMIT
        );

        // 3. Inline-only sliced StringViewArray with a bloated views buffer.
        let inline_vals: Vec<&str> = vec!["short"; 4096];
        let inline_batch = RecordBatch::try_from_iter(vec![(
            "tag",
            Arc::new(StringViewArray::from(inline_vals)) as ArrayRef,
        )])
        .unwrap();
        let inline_slices: Vec<RecordBatch> =
            (0..10).map(|i| inline_batch.slice(i * 10, 2)).collect();
        assert!(
            inline_slices
                .iter()
                .map(RecordBatch::get_array_memory_size)
                .sum::<usize>()
                > TEST_LIMIT
        );
        let admitted_inline =
            admit_batches(inline_slices, 1000, TEST_LIMIT, &ExecutionBudget::default()).unwrap();
        assert!(
            admitted_inline
                .iter()
                .map(RecordBatch::get_array_memory_size)
                .sum::<usize>()
                <= TEST_LIMIT
        );

        // 4. Non-bloated slices sharing one backing buffer (each slice uses >50% of
        //    a buffer smaller than the limit, so raw sum exceeds limit while unique
        //    physical & logical bytes stay within the limit).
        let medium_vals: Vec<String> = (0..200)
            .map(|i| format!("med-{i:03}-{}", "m".repeat(120)))
            .collect();
        let medium_batch = RecordBatch::try_from_iter(vec![(
            "label",
            Arc::new(StringViewArray::from(medium_vals)) as ArrayRef,
        )])
        .unwrap();
        // Two overlapping halves that together stay <= TEST_LIMIT logically (~48 KiB)
        // and share one ~28 KiB physical backing buffer, while raw sum exceeds TEST_LIMIT.
        let half_a = medium_batch.slice(0, 120);
        let half_b = medium_batch.slice(80, 120);
        let medium_limit = medium_batch.get_array_memory_size() + 24 * 1024;
        assert!(half_a.get_array_memory_size() + half_b.get_array_memory_size() > medium_limit);
        assert!(
            admit_batches(
                vec![half_a, half_b],
                1000,
                medium_limit,
                &ExecutionBudget::default()
            )
            .is_ok()
        );

        // 5. Sliced BinaryViewArray also compacts cleanly.
        let bin_vals: Vec<Vec<u8>> = (0..512).map(|_| vec![0xab; 128]).collect();
        let bin_refs: Vec<&[u8]> = bin_vals.iter().map(Vec::as_slice).collect();
        let bin_batch = RecordBatch::try_from_iter(vec![(
            "payload",
            Arc::new(BinaryViewArray::from(bin_refs)) as ArrayRef,
        )])
        .unwrap();
        let bin_slices: Vec<RecordBatch> = (0..4).map(|i| bin_batch.slice(i * 4, 2)).collect();
        assert!(
            bin_slices
                .iter()
                .map(RecordBatch::get_array_memory_size)
                .sum::<usize>()
                > TEST_LIMIT
        );
        assert!(admit_batches(bin_slices, 1000, TEST_LIMIT, &ExecutionBudget::default()).is_ok());

        // 6. Genuinely oversized StringViewArray is still rejected.
        let oversized_vals: Vec<String> = (0..1024)
            .map(|i| format!("big-{i:04}-{}", "z".repeat(128)))
            .collect();
        let oversized_batch = RecordBatch::try_from_iter(vec![(
            "label",
            Arc::new(StringViewArray::from(oversized_vals)) as ArrayRef,
        )])
        .unwrap();
        let err = admit_batches(
            vec![oversized_batch],
            10_000,
            TEST_LIMIT,
            &ExecutionBudget::default(),
        )
        .unwrap_err();
        assert_eq!(err.message, "input data exceeds 64 MiB; narrow the query");

        // 7. Duplicate-view amplification (many slices referencing the same buffer
        //    so logical bytes exceed the limit) is still rejected.
        let repeated_slices: Vec<RecordBatch> = (0..8).map(|_| medium_batch.clone()).collect();
        let err = admit_batches(
            repeated_slices,
            10_000,
            TEST_LIMIT,
            &ExecutionBudget::default(),
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "cumulative scan byte limit exceeded; narrow the query"
        );
    }

    #[test]
    fn otlp_no_recorded_value_flags_become_stale_nan_in_instant_and_range_queries() {
        use arrow_array::{Float64Array, Int64Array, StringArray};

        let batch = RecordBatch::try_from_iter(vec![
            (
                "metric_name",
                Arc::new(StringArray::from(vec![
                    "cpu_usage",
                    "cpu_usage",
                    "cpu_usage",
                    "http_requests_total",
                    "http_requests_total",
                ])) as ArrayRef,
            ),
            (
                "metric_type",
                Arc::new(StringArray::from(vec![
                    "gauge", "gauge", "gauge", "sum", "sum",
                ])) as ArrayRef,
            ),
            (
                "aggregation_temporality",
                Arc::new(Int64Array::from(vec![None, None, None, Some(2), Some(2)])) as ArrayRef,
            ),
            (
                "data_point_flags",
                Arc::new(Int64Array::from(vec![0, 1, 0, 0, 1])) as ArrayRef,
            ),
            (
                "time_unix_nano",
                Arc::new(TimestampNanosecondArray::from(vec![
                    1_000_000_000_i64,   // t = 1s (1000 ms)
                    61_000_000_000_i64,  // t = 61s (61000 ms) - stale marker with NULL value
                    121_000_000_000_i64, // t = 121s (121000 ms) - fresh sample
                    1_000_000_000_i64,   // t = 1s
                    61_000_000_000_i64,  // t = 61s - stale marker with dummy numeric value
                ])) as ArrayRef,
            ),
            (
                "data_point_value",
                Arc::new(Float64Array::from(vec![
                    Some(42.0),
                    None, // OTLP NO_RECORDED_VALUE points commonly omit numeric value
                    Some(55.0),
                    Some(10.0),
                    Some(0.0),
                ])) as ArrayRef,
            ),
            (
                "service_name",
                Arc::new(StringArray::from(vec!["api", "api", "api", "api", "api"])) as ArrayRef,
            ),
        ])
        .unwrap();

        // Gauge instant & range evaluation across live -> stale -> live
        let gauge_plan = QueryPlan::parse("cpu_usage").unwrap();
        let mut budget = ExecutionBudget::default();
        let mut grouped = GroupedSeries::default();
        group_rows(&gauge_plan, &mut grouped, &batch, &mut budget).unwrap();
        let series = finish_series(grouped, &budget).unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].samples.len(), 3);
        assert_eq!(series[0].samples[1].value.to_bits(), promql::STALE_NAN_BITS);

        // Instant query at t=10s sees 42.0
        let before_stale = promql::evaluate(&gauge_plan, &series, 10_000).unwrap();
        match before_stale {
            promql::QueryValue::Vector(points) => {
                assert_eq!(points.len(), 1);
                assert_eq!(points[0].sample.value, 42.0);
            }
            other => panic!("expected Vector, got {other:?}"),
        }

        // Instant query at t=70s (after stale marker at 61s) omits the stale series
        let at_stale = promql::evaluate(&gauge_plan, &series, 70_000).unwrap();
        assert_eq!(at_stale, promql::QueryValue::Vector(vec![]));

        // Instant query at t=130s (after fresh sample at 121s) returns 55.0
        let after_recovery = promql::evaluate(&gauge_plan, &series, 130_000).unwrap();
        match after_recovery {
            promql::QueryValue::Vector(points) => {
                assert_eq!(points.len(), 1);
                assert_eq!(points[0].sample.value, 55.0);
            }
            other => panic!("expected Vector, got {other:?}"),
        }

        // Range query from t=10s to t=130s step 60s has points at 10s (42.0) and 130s (55.0), skipping 70s
        let range = promql::evaluate_range(&gauge_plan, &series, 10_000, 130_000, 60_000).unwrap();
        match range {
            promql::QueryValue::Matrix(mat) => {
                assert_eq!(mat.len(), 1);
                let pts: Vec<(i64, f64)> = mat[0]
                    .samples
                    .iter()
                    .map(|s| (s.timestamp_ms, s.value))
                    .collect();
                assert_eq!(pts, vec![(10_000, 42.0), (130_000, 55.0)]);
            }
            other => panic!("expected Matrix, got {other:?}"),
        }

        // Range function ignores stale NaN markers
        let count_plan = QueryPlan::parse("count_over_time(cpu_usage[5m])").unwrap();
        let count_val = promql::evaluate(&count_plan, &series, 130_000).unwrap();
        match count_val {
            promql::QueryValue::Vector(points) => {
                assert_eq!(points.len(), 1);
                assert_eq!(points[0].sample.value, 2.0);
            }
            other => panic!("expected Vector, got {other:?}"),
        }

        // Cumulative sum with NO_RECORDED_VALUE flag also produces STALE_NAN_BITS cleanly
        let sum_plan = QueryPlan::parse("http_requests_total").unwrap();
        let mut sum_grouped = GroupedSeries::default();
        group_rows(&sum_plan, &mut sum_grouped, &batch, &mut budget).unwrap();
        let sum_series = finish_series(sum_grouped, &budget).unwrap();
        assert_eq!(sum_series.len(), 1);
        assert_eq!(
            sum_series[0].samples[1].value.to_bits(),
            promql::STALE_NAN_BITS
        );
        assert_eq!(
            promql::evaluate(&sum_plan, &sum_series, 70_000).unwrap(),
            promql::QueryValue::Vector(vec![])
        );
    }
}
