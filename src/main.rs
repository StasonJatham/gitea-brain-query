mod cli;
mod config;
mod index;
mod memory;
mod rank;
mod source;

use std::{
    collections::HashMap,
    env, fs,
    path::Path,
    sync::{Arc, Mutex, RwLock, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State, rejection::JsonRejection},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use axum_server::tls_rustls::RustlsConfig;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, oneshot, watch},
};

use crate::{
    config::{Config, safe_path, secret},
    index::{
        Builder, Corpus, Lookup, ReadLookup, SearchFilters, SearchKey, Snapshot, SourceExcerpt,
        clean_staging, deadline, lock_index, search_terms, valid_date,
    },
    source::Upstream,
};

struct App {
    token: String,
    current: RwLock<Current>,
    web: Option<Url>,
    query_timeout_ms: u64,
    max_stale_seconds: i64,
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

#[derive(Default)]
struct Current {
    index: Option<Arc<Snapshot>>,
    upstream_revision: Option<String>,
    last_checked_at: Option<i64>,
    refresh_failed: bool,
    last_verified_at: Option<i64>,
    checkpoint_at: i64,
}

impl Current {
    fn stale(&self) -> bool {
        self.refresh_failed
            || self.index.as_ref().map(|index| &index.revision) != self.upstream_revision.as_ref()
            || self.index.is_none()
    }

    fn usable(&self, max_stale_seconds: i64) -> bool {
        self.index.is_some()
            && (!self.stale()
                || self.last_verified_at.is_some_and(|verified| {
                    max_stale_seconds > 0 && now().saturating_sub(verified) < max_stale_seconds
                }))
    }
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
        if !safe_path(&self.path) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_source_path"));
        }
        if !matches!(self.revision.len(), 40 | 64)
            || !self.revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_revision"));
        }
        if self.start_line == 0
            || self.end_line < self.start_line
            || self.end_line - self.start_line >= 100
        {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_line_range"));
        }
        Ok(())
    }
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

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let command = args.next().context(cli::USAGE)?;
    if command == "--help" || command == "-h" {
        println!("{}", cli::USAGE);
        return Ok(());
    }
    if command == "--version" || command == "-V" {
        println!("{}", cli::VERSION);
        return Ok(());
    }
    if command == "query" {
        let query = args
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| anyhow::anyhow!("query arguments must be UTF-8"))
            })
            .collect::<Result<Vec<_>>>();
        if let Err(error) = query.and_then(cli::query) {
            cli::report_error(&error);
            std::process::exit(1);
        }
        return Ok(());
    }
    let path = if command == "serve" {
        args.next()
            .context("usage: gitea-brain-query serve CONFIG.toml")?
    } else {
        command
    };
    ensure!(
        args.next().is_none(),
        "usage: gitea-brain-query serve CONFIG.toml"
    );
    serve(Path::new(&path))
}

#[tokio::main(worker_threads = 2)]
async fn serve(path: &Path) -> Result<()> {
    let config = Config::load(path)?;
    let token = secret(&config.token_env)?;
    let identity = config.identity()?;
    let index_lock = lock_index(&config.index)?;
    let web = config.source.web_url()?;
    clean_staging(&config.index).context("purge abandoned staging files")?;
    let index = match Snapshot::open(&config.index, &identity, &config.sqlite, web.as_ref()) {
        Ok(index) => index.map(Arc::new),
        Err(error) => {
            eprintln!("cached index unavailable; will rebuild: {error:#}");
            None
        }
    };
    let last_verified_at = index.as_ref().map(|index| index.checkpoint_at);
    let app = Arc::new(App {
        token,
        current: RwLock::new(Current {
            index,
            last_verified_at,
            checkpoint_at: last_verified_at.unwrap_or_default(),
            ..Current::default()
        }),
        web,
        query_timeout_ms: config.query_timeout_ms,
        max_stale_seconds: config.max_stale_seconds as i64,
        memory_enabled: !config.include.memory.is_empty(),
        permits: Arc::new(Semaphore::new(config.max_queries)),
        searches: Mutex::new(HashMap::new()),
    });
    let tls = match &config.tls {
        Some(settings) => Some(
            RustlsConfig::from_pem_file(&settings.certificate, &settings.private_key)
                .await
                .context("load query service TLS certificate")?,
        ),
        None => None,
    };
    let listener = TcpListener::bind(config.bind)
        .await
        .context("bind query service")?;
    eprintln!("listening on {}", listener.local_addr()?);
    let refresh_app = Arc::clone(&app);
    let (stop, stop_signal) = mpsc::channel();
    let (finished, refresh_finished) = oneshot::channel();
    let refresher = thread::Builder::new()
        .name("index-refresh".into())
        .spawn(move || {
            let _index_lock = index_lock;
            let delay = Duration::from_secs(config.refresh_seconds);
            let mut upstream = None;
            loop {
                let result = (|| {
                    if upstream.is_none() {
                        upstream = Some(Upstream::new(&config)?);
                    }
                    refresh(
                        &refresh_app,
                        &config,
                        &identity,
                        upstream.as_ref().context("upstream unavailable")?,
                    )
                })();
                if let Err(error) = result {
                    eprintln!("index refresh failed: {error:#}");
                    if let Ok(mut current) = refresh_app.current.write() {
                        current.refresh_failed = true;
                        current.last_checked_at = Some(now());
                    }
                }
                if let Err(error) = maintain(&refresh_app, &config) {
                    eprintln!("index maintenance failed: {error:#}");
                }
                if !matches!(
                    stop_signal.recv_timeout(delay),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
            let _ = finished.send(());
        })
        .context("start index refresh worker")?;

    let api = Router::new()
        .route("/v1/status", get(status))
        .route("/v1/docs", post(docs))
        .route("/v1/memory", post(memory_search))
        .route("/v1/target", post(target))
        .route("/v1/read", post(read_document))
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
    let router = api
        .route("/livez", get(|| async { StatusCode::NO_CONTENT }))
        .route("/readyz", get(ready))
        .layer(DefaultBodyLimit::max(2048))
        .with_state(app);
    let server = if let Some(tls) = tls {
        let handle = axum_server::Handle::new();
        let server =
            axum_server::from_tcp_rustls(listener.into_std()?, tls)?.handle(handle.clone());
        let signal = tokio::spawn(async move {
            shutdown().await;
            let _ = stop.send(());
            handle.graceful_shutdown(Some(Duration::from_secs(3)));
        });
        let result = server.serve(router.into_make_service()).await;
        signal.abort();
        result
    } else {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                shutdown().await;
                let _ = stop.send(());
            })
            .await
    };
    if tokio::time::timeout(Duration::from_secs(2), refresh_finished)
        .await
        .is_ok()
    {
        refresher
            .join()
            .map_err(|_| anyhow::anyhow!("index refresh worker failed"))?;
    } else {
        eprintln!("index refresh exceeded the shutdown grace period");
    }
    server?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn refresh(app: &App, config: &Config, identity: &str, upstream: &Upstream<'_>) -> Result<()> {
    let started = std::time::Instant::now();
    let revision = upstream
        .revision(config.source.branch())
        .context("check upstream branch revision")?;
    let updated = now();
    let checkpoint_interval = (config.max_stale_seconds / 4).clamp(1, 300) as i64;
    let checkpoint_due = {
        let mut current = app
            .current
            .write()
            .map_err(|_| anyhow::anyhow!("index state unavailable"))?;
        current.last_checked_at = Some(updated);
        current.upstream_revision = Some(revision.clone());
        current.refresh_failed = false;
        if current
            .index
            .as_ref()
            .is_some_and(|index| index.revision == revision)
        {
            current.last_verified_at = Some(updated);
            Some(updated.saturating_sub(current.checkpoint_at) >= checkpoint_interval)
        } else {
            None
        }
    };
    if let Some(due) = checkpoint_due {
        if due {
            match fs::File::open(&config.index)
                .and_then(|file| file.set_modified(SystemTime::now()))
            {
                Ok(()) => {
                    app.current
                        .write()
                        .map_err(|_| anyhow::anyhow!("index state unavailable"))?
                        .checkpoint_at = updated
                }
                Err(error) => eprintln!("could not record index verification checkpoint: {error}"),
            }
        }
        return Ok(());
    }
    let mut builder = Builder::new(&config.index).context("create staging index")?;
    let counts = upstream
        .read_archive(&revision, &config.include, |stream, has_prefix| {
            builder.populate(
                stream,
                has_prefix,
                &config.include,
                identity,
                &revision,
                now(),
            )
        })
        .context("index upstream snapshot")?;
    let index = builder.publish(&config.index, identity, &config.sqlite, app.web.as_ref())?;
    {
        let mut current = app
            .current
            .write()
            .map_err(|_| anyhow::anyhow!("index state unavailable"))?;
        current.checkpoint_at = index.checkpoint_at;
        current.last_verified_at = Some(now());
        current.index = Some(Arc::new(index));
    }
    eprintln!(
        "indexed {revision}: {} documents, {} memory records, {} systems in {:.3}s",
        counts.documents,
        counts.memories,
        counts.systems,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn maintain(app: &App, config: &Config) -> Result<()> {
    let (index, usable) = {
        let current = app
            .current
            .read()
            .map_err(|_| anyhow::anyhow!("index state unavailable"))?;
        (current.index.clone(), current.usable(app.max_stale_seconds))
    };
    let Some(index) = index else { return Ok(()) };
    index.evict_idle_results();
    if !usable {
        match fs::remove_file(&config.index) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("purge expired SQLite snapshot"),
        }
        let mut current = app
            .current
            .write()
            .map_err(|_| anyhow::anyhow!("index state unavailable"))?;
        current.index = None;
        current.last_verified_at = None;
        current.checkpoint_at = 0;
        eprintln!("purged expired index {}", index.revision);
    }
    Ok(())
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

async fn execute<T: Send + 'static>(
    app: Arc<App>,
    target_only: bool,
    query: impl FnOnce(&Snapshot, Option<&Url>) -> Result<T, ApiError> + Send + 'static,
) -> Result<Json<QueryResult<T>>, ApiError> {
    let (index, stale) = active_snapshot(&app)?;
    let permit = Arc::clone(&app.permits)
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "query_capacity"))?;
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
            let permit = Arc::clone(&app.permits)
                .try_acquire_owned()
                .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "query_capacity"))?;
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

fn source_excerpt(
    index: &Snapshot,
    request: &ReadRequest,
    web: Option<&Url>,
) -> Result<SourceExcerpt, ApiError> {
    if !index.revision.eq_ignore_ascii_case(&request.revision) {
        return Err(ApiError(StatusCode::CONFLICT, "revision_mismatch"));
    }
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

fn batch_search(
    index: &Snapshot,
    web: Option<&Url>,
    request: Search,
    corpus: Corpus,
    memory_enabled: bool,
    expires: Instant,
) -> Result<BatchValue, ApiError> {
    let search = request.into_key(corpus)?;
    if corpus == Corpus::Memory && !memory_enabled {
        return empty_search().map(BatchValue::Json);
    }
    index
        .search(search, web, expires)
        .map(BatchValue::Json)
        .map_err(ApiError::from_query)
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
    let memory_enabled = app.memory_enabled;
    execute(app, false, move |index, web| {
        let items: Vec<_> = request
            .requests
            .into_iter()
            .map(|operation| {
                let (op, result) = match operation {
                    BatchOperation::Docs(request) => (
                        "docs",
                        batch_search(index, web, request, Corpus::Docs, memory_enabled, expires),
                    ),
                    BatchOperation::Memory(request) => (
                        "memory",
                        batch_search(index, web, request, Corpus::Memory, memory_enabled, expires),
                    ),
                    BatchOperation::Target(request) => (
                        "target",
                        target_id(&request.query)
                            .and_then(|query| {
                                index.target(query, web).map_err(ApiError::from_query)
                            })
                            .and_then(lookup_error)
                            .map(BatchValue::Json),
                    ),
                    BatchOperation::Targets(request) => (
                        "targets",
                        batch_target_ids(request)
                            .and_then(|queries| target_results(index, &queries, web))
                            .map(BatchValue::Targets),
                    ),
                    BatchOperation::Read(request) => (
                        "read",
                        request
                            .validate()
                            .and_then(|()| source_excerpt(index, &request, web))
                            .map(BatchValue::Source),
                    ),
                };
                match result {
                    Ok(result) => BatchItem::Found { op, result },
                    Err(ApiError(status, error)) => BatchItem::Error {
                        op,
                        error,
                        http_status: status.as_u16(),
                    },
                }
            })
            .collect();
        Ok(items)
    })
    .await
}
