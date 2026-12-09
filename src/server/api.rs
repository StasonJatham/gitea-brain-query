use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
    time::Instant,
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State, rejection::JsonRejection},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::{
    config::{Config, safe_path},
    index::{
        Corpus, Lookup, MAX_FULL_READ_BYTES, ReadLookup, SearchFilters, SearchKey, Snapshot,
        SourceExcerpt, deadline, search_terms, valid_date,
    },
};

use super::Current;

pub(super) struct App {
    token: String,
    pub(super) current: RwLock<Current>,
    pub(super) web: Option<Url>,
    query_timeout_ms: u64,
    pub(super) max_stale_seconds: i64,
    memory_enabled: bool,
    permits: Arc<Semaphore>,
    searches: Mutex<HashMap<FlightKey, watch::Receiver<Option<SearchResult>>>>,
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct FlightKey {
    revision: String,
    search: SearchKey,
}

type SearchResult = Result<Arc<RawValue>, ApiError>;

impl App {
    pub(super) fn new(config: &Config, token: String, current: Current, web: Option<Url>) -> Self {
        Self {
            token,
            current: RwLock::new(current),
            web,
            query_timeout_ms: config.query_timeout_ms,
            max_stale_seconds: config.max_stale_seconds as i64,
            memory_enabled: !config.include.memory.is_empty(),
            permits: Arc::new(Semaphore::new(config.max_queries)),
            searches: Mutex::new(HashMap::new()),
        }
    }
}

pub(super) fn router(app: Arc<App>) -> Router {
    let api = Router::new()
        .route("/v1/status", get(status))
        .route("/v1/docs", post(docs))
        .route("/v1/memory", post(memory_search))
        .route("/v1/target", post(target))
        .route("/v1/read", post(read_document))
        .route("/v1/read-full", post(read_full_document))
        .route(
            "/v1/batch",
            post(batch).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/v1/targets",
            post(targets).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&app),
            authenticate,
        ));
    api.route("/livez", get(|| async { StatusCode::NO_CONTENT }))
        .route("/readyz", get(ready))
        .layer(DefaultBodyLimit::max(2048))
        .with_state(app)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    limit: Option<u8>,
    path: Option<String>,
    authority: Option<String>,
    target: Option<String>,
    status: Option<String>,
    since: Option<String>,
}

impl Search {
    fn into_key(self, corpus: Corpus) -> Result<SearchKey, ApiError> {
        let limit = self.limit.unwrap_or(5);
        let invalid = ApiError(StatusCode::BAD_REQUEST, "invalid_search");
        let path = self.path.map(|path| path.trim_end_matches('/').to_owned());
        if self.query.len() > 256
            || !(1..=20).contains(&limit)
            || path.as_deref().is_some_and(|path| !safe_path(path))
            || self.authority.as_deref().is_some_and(|authority| {
                !matches!(
                    authority,
                    "current" | "historical" | "retired" | "reference" | "unclassified"
                )
            })
            || [&self.target, &self.status]
                .into_iter()
                .flatten()
                .any(|value| {
                    value.is_empty() || value.len() > 256 || value.chars().any(char::is_control)
                })
            || self.since.as_deref().is_some_and(|date| !valid_date(date))
            || (corpus == Corpus::Docs
                && (self.target.is_some() || self.status.is_some() || self.since.is_some()))
            || (corpus == Corpus::Memory && self.authority.is_some())
        {
            return Err(invalid);
        }
        let terms = search_terms(&self.query).ok_or(invalid)?;
        Ok((
            terms,
            limit,
            corpus,
            SearchFilters {
                path,
                authority: self.authority,
                target: self.target,
                status: self.status,
                since: self.since,
            },
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRequest {
    path: String,
    revision: String,
    start_line: u32,
    end_line: u32,
}

impl ReadRequest {
    fn validate(&self) -> Result<(), ApiError> {
        validate_source(&self.path, &self.revision)?;
        if self.start_line == 0
            || self.end_line < self.start_line
            || self.end_line - self.start_line >= 100
        {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_line_range"));
        }
        Ok(())
    }
}

fn validate_source(path: &str, revision: &str) -> Result<(), ApiError> {
    if !safe_path(path) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_source_path"));
    }
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_revision"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FullReadRequest {
    path: String,
    revision: String,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum BatchOperation {
    Docs(Search),
    Memory(Search),
    Target(TargetQuery),
    Targets(BatchTargetQuery),
    Read(ReadRequest),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchRequest {
    requests: Vec<BatchOperation>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum BatchValue {
    Json(Arc<RawValue>),
    Targets(Vec<BatchLookup>),
    Source(SourceExcerpt),
}

#[derive(Serialize)]
#[serde(untagged)]
enum BatchItem {
    Found {
        op: &'static str,
        result: BatchValue,
    },
    Error {
        op: &'static str,
        error: &'static str,
        http_status: u16,
    },
}

impl BatchItem {
    fn new(op: &'static str, result: Result<BatchValue, ApiError>) -> Self {
        match result {
            Ok(result) => Self::Found { op, result },
            Err(ApiError(status, error)) => Self::Error {
                op,
                error,
                http_status: status.as_u16(),
            },
        }
    }
}

enum BatchWork {
    Ready(BatchItem),
    Search(&'static str, SearchKey),
    Target(TargetQuery),
    Targets(BatchTargetQuery),
    Read(ReadRequest),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetQuery {
    query: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchTargetQuery {
    queries: Vec<String>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum BatchLookup {
    Found { result: Arc<RawValue> },
    Error { error: &'static str },
}

#[derive(Serialize)]
struct QueryResult<T> {
    revision: String,
    stale: bool,
    result: T,
}

#[derive(Clone)]
struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl ApiError {
    fn unavailable() -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, "index_unavailable")
    }

    fn from_query(error: anyhow::Error) -> Self {
        if let Some(rusqlite::Error::SqliteFailure(code, _)) =
            error.downcast_ref::<rusqlite::Error>()
            && code.code == rusqlite::ErrorCode::OperationInterrupted
        {
            return Self(StatusCode::SERVICE_UNAVAILABLE, "query_timeout");
        }
        eprintln!("index query failed: {error:#}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "index_query_failed")
    }
}

async fn authenticate(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let supplied = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|authorization| authorization.strip_prefix("Bearer "));
    let valid =
        supplied.is_some_and(|token| bool::from(token.as_bytes().ct_eq(app.token.as_bytes())));
    let mut response = if valid {
        next.run(request).await
    } else {
        let mut response = ApiError(StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        response
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

async fn ready(State(app): State<Arc<App>>) -> StatusCode {
    if app
        .current
        .read()
        .is_ok_and(|current| current.usable(app.max_stale_seconds))
    {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

async fn status(State(app): State<Arc<App>>) -> Result<Json<serde_json::Value>, ApiError> {
    let current = app.current.read().map_err(|_| ApiError::unavailable())?;
    Ok(Json(json!({
        "revision": current.index.as_ref().map(|index| &index.revision),
        "upstream_revision": current.upstream_revision,
        "stale": current.stale(),
        "ready": current.usable(app.max_stale_seconds),
        "last_verified_at": current.last_verified_at,
        "indexed_at": current.index.as_ref().map(|index| index.indexed_at),
        "last_checked_at": current.last_checked_at,
        "refresh_failed": current.refresh_failed,
        "api_version": 1,
        "capabilities": {
            "read": true,
            "read_full": true,
            "batch": true,
            "search_filters": true,
            "memory": app.memory_enabled,
        },
    })))
}

fn active_snapshot(app: &App) -> Result<(Arc<Snapshot>, bool), ApiError> {
    let current = app.current.read().map_err(|_| ApiError::unavailable())?;
    if !current.usable(app.max_stale_seconds) {
        return Err(ApiError::unavailable());
    }
    Ok((
        Arc::clone(current.index.as_ref().ok_or_else(ApiError::unavailable)?),
        current.stale(),
    ))
}

fn query_permit(app: &App) -> Result<OwnedSemaphorePermit, ApiError> {
    Arc::clone(&app.permits)
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "query_capacity"))
}

async fn execute<T: Send + 'static>(
    app: Arc<App>,
    target_only: bool,
    query: impl FnOnce(&Snapshot, Option<&Url>) -> Result<T, ApiError> + Send + 'static,
) -> Result<Json<QueryResult<T>>, ApiError> {
    let (index, stale) = active_snapshot(&app)?;
    let permit = query_permit(&app)?;
    if target_only && index.targets_are_cached() {
        let _permit = permit;
        let result = query(&index, app.web.as_ref())?;
        return Ok(Json(QueryResult {
            revision: index.revision.clone(),
            stale,
            result,
        }));
    }
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = query(&index, app.web.as_ref())?;
        Ok(Json(QueryResult {
            revision: index.revision.clone(),
            stale,
            result,
        }))
    })
    .await
    .map_err(|_| ApiError::unavailable())?
}

fn json_payload<T>(request: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    request.map(|Json(payload)| payload).map_err(|error| {
        let status = error.status();
        let code = if status == StatusCode::PAYLOAD_TOO_LARGE {
            "request_too_large"
        } else {
            "invalid_request"
        };
        ApiError(status, code)
    })
}

async fn docs(
    State(app): State<Arc<App>>,
    request: Result<Json<Search>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    search_corpus(app, json_payload(request)?, Corpus::Docs).await
}

async fn memory_search(
    State(app): State<Arc<App>>,
    request: Result<Json<Search>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    search_corpus(app, json_payload(request)?, Corpus::Memory).await
}

fn empty_search() -> SearchResult {
    serde_json::value::to_raw_value(&[] as &[u8])
        .map(Arc::from)
        .map_err(|error| ApiError::from_query(error.into()))
}

async fn search_corpus(
    app: Arc<App>,
    request: Search,
    corpus: Corpus,
) -> Result<Json<QueryResult<Arc<RawValue>>>, ApiError> {
    let search = request.into_key(corpus)?;
    let (index, stale) = active_snapshot(&app)?;
    let revision = index.revision.clone();
    let result = if corpus == Corpus::Memory && !app.memory_enabled {
        empty_search()?
    } else {
        match index.cached(&search) {
            Some(results) => results,
            None => {
                share_search(
                    app,
                    index,
                    FlightKey {
                        revision: revision.clone(),
                        search,
                    },
                )
                .await?
            }
        }
    };
    Ok(Json(QueryResult {
        revision,
        stale,
        result,
    }))
}

async fn share_search(app: Arc<App>, index: Arc<Snapshot>, key: FlightKey) -> SearchResult {
    let mut receiver = {
        let mut searches = app.searches.lock().map_err(|_| ApiError::unavailable())?;
        if let Some(receiver) = searches.get(&key) {
            receiver.clone()
        } else {
            let permit = query_permit(&app)?;
            let (sender, receiver) = watch::channel(None);
            searches.insert(key.clone(), receiver.clone());
            let app = Arc::clone(&app);
            let deadline = deadline(app.query_timeout_ms);
            tokio::spawn(async move {
                let key_to_run = key.clone();
                let web = app.web.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    index
                        .search(key_to_run.search, web.as_ref(), deadline)
                        .map_err(ApiError::from_query)
                })
                .await
                .unwrap_or_else(|_| Err(ApiError::unavailable()));
                sender.send_replace(Some(result));
                if let Ok(mut searches) = app.searches.lock() {
                    searches.remove(&key);
                }
            });
            receiver
        }
    };
    let result = receiver
        .wait_for(Option::is_some)
        .await
        .map_err(|_| ApiError::unavailable())?;
    result.as_ref().cloned().ok_or_else(ApiError::unavailable)?
}

fn target_id(query: &str) -> Result<&str, ApiError> {
    let query = query.trim();
    if query.is_empty() || query.len() > 256 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_target"));
    }
    Ok(query)
}

fn lookup_error(result: Lookup) -> Result<Arc<RawValue>, ApiError> {
    match result {
        Lookup::Found(target) => Ok(target),
        Lookup::Missing => Err(ApiError(StatusCode::NOT_FOUND, "target_not_found")),
        Lookup::Ambiguous => Err(ApiError(StatusCode::CONFLICT, "ambiguous_target")),
    }
}

async fn target(
    State(app): State<Arc<App>>,
    request: Result<Json<TargetQuery>, JsonRejection>,
) -> Result<Response, ApiError> {
    let request = json_payload(request)?;
    let query = target_id(&request.query)?.to_owned();
    let Json(response) = execute(app, true, move |index, web| {
        index.target(&query, web).map_err(ApiError::from_query)
    })
    .await?;
    match lookup_error(response.result) {
        Ok(target) => Ok(Json(QueryResult {
            result: target,
            revision: response.revision,
            stale: response.stale,
        })
        .into_response()),
        Err(ApiError(status, code)) => Ok((
            status,
            Json(json!({
                "error": code,
                "revision": response.revision,
                "stale": response.stale,
            })),
        )
            .into_response()),
    }
}

fn batch_target_ids(request: BatchTargetQuery) -> Result<Vec<String>, ApiError> {
    if request.queries.is_empty() || request.queries.len() > 100 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_target_count"));
    }
    request
        .queries
        .into_iter()
        .map(|query| {
            let trimmed = target_id(&query)?;
            Ok(if trimmed.len() == query.len() {
                query
            } else {
                trimmed.to_owned()
            })
        })
        .collect()
}

fn target_results(
    index: &Snapshot,
    queries: &[String],
    web: Option<&Url>,
) -> Result<Vec<BatchLookup>, ApiError> {
    Ok(index
        .targets(queries, web)
        .map_err(ApiError::from_query)?
        .into_iter()
        .map(|entry| match lookup_error(entry) {
            Ok(result) => BatchLookup::Found { result },
            Err(ApiError(_, error)) => BatchLookup::Error { error },
        })
        .collect())
}

async fn targets(
    State(app): State<Arc<App>>,
    request: Result<Json<BatchTargetQuery>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let queries = batch_target_ids(json_payload(request)?)?;
    execute(app, true, move |index, web| {
        target_results(index, &queries, web)
    })
    .await
}

fn require_revision(index: &Snapshot, revision: &str) -> Result<(), ApiError> {
    if index.revision.eq_ignore_ascii_case(revision) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::CONFLICT, "revision_mismatch"))
    }
}

fn source_excerpt(
    index: &Snapshot,
    request: &ReadRequest,
    web: Option<&Url>,
) -> Result<SourceExcerpt, ApiError> {
    require_revision(index, &request.revision)?;
    match index
        .read_document(&request.path, request.start_line, request.end_line, web)
        .map_err(ApiError::from_query)?
    {
        ReadLookup::Found(excerpt) => Ok(excerpt),
        ReadLookup::Missing => Err(ApiError(StatusCode::NOT_FOUND, "source_not_found")),
        ReadLookup::Range => Err(ApiError(StatusCode::NOT_FOUND, "source_line_not_found")),
    }
}

async fn read_document(
    State(app): State<Arc<App>>,
    request: Result<Json<ReadRequest>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let request = json_payload(request)?;
    request.validate()?;
    execute(app, false, move |index, web| {
        source_excerpt(index, &request, web)
    })
    .await
}

async fn read_full_document(
    State(app): State<Arc<App>>,
    request: Result<Json<FullReadRequest>, JsonRejection>,
) -> Result<String, ApiError> {
    let request = json_payload(request)?;
    validate_source(&request.path, &request.revision)?;
    let Json(response) = execute(app, false, move |index, _| {
        require_revision(index, &request.revision)?;
        let text = index
            .document_body(&request.path)
            .map_err(ApiError::from_query)?
            .ok_or(ApiError(StatusCode::NOT_FOUND, "source_not_found"))?;
        if text.len() > MAX_FULL_READ_BYTES {
            return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "source_too_large"));
        }
        Ok(text)
    })
    .await?;
    Ok(response.result)
}

fn prepare_batch_search(
    index: &Snapshot,
    request: Search,
    corpus: Corpus,
    memory_enabled: bool,
) -> BatchWork {
    let op = if corpus == Corpus::Docs {
        "docs"
    } else {
        "memory"
    };
    let search = match request.into_key(corpus) {
        Ok(search) => search,
        Err(error) => return BatchWork::Ready(BatchItem::new(op, Err(error))),
    };
    if corpus == Corpus::Memory && !memory_enabled {
        return BatchWork::Ready(BatchItem::new(op, empty_search().map(BatchValue::Json)));
    }
    match index.cached(&search) {
        Some(result) => BatchWork::Ready(BatchItem::new(op, Ok(BatchValue::Json(result)))),
        None => BatchWork::Search(op, search),
    }
}

fn batch_target(
    index: &Snapshot,
    request: &TargetQuery,
    web: Option<&Url>,
) -> Result<BatchValue, ApiError> {
    let query = target_id(&request.query)?;
    lookup_error(index.target(query, web).map_err(ApiError::from_query)?).map(BatchValue::Json)
}

impl BatchWork {
    fn prepare(operation: BatchOperation, index: &Snapshot, app: &App) -> Self {
        match operation {
            BatchOperation::Docs(request) => {
                prepare_batch_search(index, request, Corpus::Docs, app.memory_enabled)
            }
            BatchOperation::Memory(request) => {
                prepare_batch_search(index, request, Corpus::Memory, app.memory_enabled)
            }
            BatchOperation::Target(request) if index.targets_are_cached() => Self::Ready(
                BatchItem::new("target", batch_target(index, &request, app.web.as_ref())),
            ),
            BatchOperation::Target(request) => Self::Target(request),
            BatchOperation::Targets(request) => Self::Targets(request),
            BatchOperation::Read(request) => Self::Read(request),
        }
    }

    fn finish(self, index: &Snapshot, web: Option<&Url>, expires: Instant) -> BatchItem {
        let (op, result) = match self {
            Self::Ready(item) => return item,
            Self::Search(op, search) => (
                op,
                index
                    .search(search, web, expires)
                    .map(BatchValue::Json)
                    .map_err(ApiError::from_query),
            ),
            Self::Target(request) => ("target", batch_target(index, &request, web)),
            Self::Targets(request) => (
                "targets",
                batch_target_ids(request)
                    .and_then(|queries| target_results(index, &queries, web))
                    .map(BatchValue::Targets),
            ),
            Self::Read(request) => (
                "read",
                request
                    .validate()
                    .and_then(|()| source_excerpt(index, &request, web))
                    .map(BatchValue::Source),
            ),
        };
        BatchItem::new(op, result)
    }
}

async fn batch(
    State(app): State<Arc<App>>,
    request: Result<Json<BatchRequest>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let request = json_payload(request)?;
    if !(1..=16).contains(&request.requests.len()) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_batch_count"));
    }
    let expires = deadline(app.query_timeout_ms);
    let (index, stale) = active_snapshot(&app)?;
    let permit = query_permit(&app)?;
    let work: Vec<_> = request
        .requests
        .into_iter()
        .map(|operation| BatchWork::prepare(operation, &index, &app))
        .collect();
    let ready = work
        .iter()
        .all(|operation| matches!(operation, BatchWork::Ready(_)));
    let finish = move || {
        let _permit = permit;
        Json(QueryResult {
            revision: index.revision.clone(),
            stale,
            result: work
                .into_iter()
                .map(|operation| operation.finish(&index, app.web.as_ref(), expires))
                .collect::<Vec<_>>(),
        })
    };
    if ready {
        Ok(finish())
    } else {
        tokio::task::spawn_blocking(finish)
            .await
            .map_err(|_| ApiError::unavailable())
    }
}
