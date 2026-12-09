use std::{
    borrow::Cow,
    env,
    error::Error,
    fmt,
    io::{self, Read, Write},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, StatusCode, Url, header};
use serde::Deserialize;
use serde_json::{Map, Value, json, value::RawValue};

use crate::{
    config::{extend_url, safe_path, secret, validated_url},
    index::valid_date,
};

pub const VERSION: &str = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"));

pub const USAGE: &str = "Usage:
  gitea-brain-query serve CONFIG.toml
  gitea-brain-query CONFIG.toml
  gitea-brain-query --version
  gitea-brain-query query docs TEXT [--limit N] [--path PATH] [--authority AUTHORITY]
  gitea-brain-query query memory TEXT [--limit N] [--path PATH] [--target ID] [--status STATUS] [--since YYYY-MM-DD]
  gitea-brain-query query target ID
  gitea-brain-query query targets ID [ID ...]
  gitea-brain-query query status
  gitea-brain-query query read PATH --at REV --lines START:END
  gitea-brain-query query read PATH --at REV --full
  gitea-brain-query query batch --stdin
  gitea-brain-query query wait --revision SHA --timeout 20s
  gitea-brain-query query --compact [--snippet-chars N] COMMAND [ARGS]

Query settings:
  BRAIN_QUERY_URL         Service URL (default http://127.0.0.1:8080)
  BRAIN_QUERY_TOKEN       Query service bearer token
  BRAIN_QUERY_TIMEOUT_MS  Request timeout (default 900 ms)";

const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;
const MAX_BATCH_BYTES: u64 = 32 * 1024;
const MAX_BATCH_REQUESTS: usize = 16;
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_WAIT: Duration = Duration::from_secs(300);

enum Command {
    Request(&'static str, Option<Value>),
    Batch,
    Wait { revision: String, timeout: Duration },
}

#[derive(Debug)]
struct QueryError {
    code: &'static str,
    message: &'static str,
    http_status: Option<StatusCode>,
    retryable: bool,
}

impl QueryError {
    fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            http_status: None,
            retryable: false,
        }
    }

    fn from_response(status: StatusCode, body: &[u8]) -> Self {
        let detail = serde_json::from_slice::<Value>(body).ok();
        // Service responses can be supplied by a proxy. Emit only known error codes.
        const CODES: &[&str] = &[
            "ambiguous_target",
            "index_query_failed",
            "index_unavailable",
            "invalid_batch_count",
            "invalid_line_range",
            "invalid_request",
            "invalid_revision",
            "invalid_search",
            "invalid_source_path",
            "invalid_target",
            "invalid_target_count",
            "query_capacity",
            "query_timeout",
            "request_too_large",
            "revision_mismatch",
            "source_line_not_found",
            "source_not_found",
            "source_too_large",
            "target_not_found",
            "unauthorized",
        ];
        let code = detail
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            .and_then(|error| CODES.iter().copied().find(|code| *code == error))
            .unwrap_or("query_failed");
        Self {
            code,
            message: "query service returned an HTTP error",
            http_status: Some(status),
            retryable: matches!(
                status,
                StatusCode::REQUEST_TIMEOUT
                    | StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            ),
        }
    }

    fn from_transport(error: &(dyn Error + 'static)) -> Self {
        let causes = std::iter::successors(Some(error), |error| (*error).source());
        let mut failure = Self::new("query_transport", "could not complete the query request");
        for cause in causes {
            if cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
                || cause
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::TimedOut)
            {
                return Self {
                    code: "request_timeout",
                    message: "query request timed out",
                    retryable: true,
                    ..failure
                };
            }
            failure.retryable |= cause.downcast_ref::<io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                )
            });
        }
        failure
    }
}

impl fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl Error for QueryError {}

pub fn report_error(error: &anyhow::Error) {
    let output = match error.downcast_ref::<QueryError>() {
        Some(error) => {
            let mut output = json!({"error": error.code, "message": error.message});
            if let Some(status) = error.http_status {
                output["http_status"] = json!(status.as_u16());
            }
            output
        }
        None => json!({"error": "invalid_arguments", "message": error.to_string()}),
    };
    eprintln!("{output}");
}

pub fn query(args: Vec<String>) -> Result<()> {
    let (compact, args) = match args.as_slice() {
        [flag, rest @ ..] if flag == "--compact" => {
            let (limit, command) = match rest {
                [option, limit, command @ ..] if option == "--snippet-chars" => {
                    let limit: usize =
                        limit.parse().context("--snippet-chars requires a number")?;
                    ensure!((1..=320).contains(&limit), "--snippet-chars must be 1–320");
                    (limit, command)
                }
                _ => (320, rest),
            };
            (Some(limit), command)
        }
        rest => (None, rest),
    };
    if let Some(help) = help(args) {
        println!("{help}");
        return Ok(());
    }

    let command = parse(args)?;
    let full_read = matches!(&command, Command::Request("read-full", _));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| QueryError::new("invalid_configuration", "cannot initialize query client"))?;
    let response = runtime.block_on(execute(command))?;
    if full_read {
        std::str::from_utf8(&response)
            .map_err(|_| QueryError::new("invalid_response", "invalid UTF-8 from query service"))?;
        io::stdout()
            .lock()
            .write_all(&response)
            .map_err(|_| QueryError::new("output_error", "cannot write query output"))?;
        return Ok(());
    }
    let output = match compact {
        Some(limit) => {
            let mut response: Value = serde_json::from_slice(&response).map_err(|_| {
                QueryError::new("invalid_response", "invalid JSON from query service")
            })?;
            if let Some(result) = response.get_mut("result") {
                compact_result(result, limit);
            }
            Cow::Owned(
                serde_json::to_string(&response).context("serialize compact query response")?,
            )
        }
        None => {
            let raw: &RawValue = serde_json::from_slice(&response).map_err(|_| {
                QueryError::new("invalid_response", "invalid JSON from query service")
            })?;
            Cow::Borrowed(raw.get())
        }
    };
    writeln!(io::stdout().lock(), "{output}")
        .map_err(|_| QueryError::new("output_error", "cannot write query output"))?;
    Ok(())
}

fn compact_result(result: &mut Value, limit: usize) {
    match result {
        Value::Array(items) => {
            for item in items {
                compact_result(item, limit);
            }
        }
        Value::Object(fields) => {
            fields.retain(|name, value| name != "url" && !value.is_null());
            if let Some(Value::String(snippet)) = fields.get_mut("snippet")
                && let Some((end, _)) = snippet.char_indices().nth(limit)
                && let Some((last, _)) = snippet[..end].char_indices().next_back()
            {
                snippet.truncate(last);
                snippet.push('…');
            }
            for name in ["result", "access"] {
                if let Some(value) = fields.get_mut(name) {
                    compact_result(value, limit);
                }
            }
        }
        _ => {}
    }
}

async fn execute(command: Command) -> Result<Vec<u8>> {
    match command {
        Command::Request(endpoint, payload) => {
            let payload = payload.map(|body| body.to_string().into_bytes());
            QueryClient::from_env()?
                .request(endpoint, payload, None)
                .await
        }
        Command::Batch => {
            let payload = read_batch(io::stdin().lock())?;
            QueryClient::from_env()?
                .request("batch", Some(payload), None)
                .await
        }
        Command::Wait { revision, timeout } => {
            QueryClient::from_env()?.wait(&revision, timeout).await
        }
    }
}

fn help(args: &[String]) -> Option<&'static str> {
    let Some((command, rest)) = args.split_first() else {
        return Some(USAGE);
    };
    let help_flag = |arg: &String| matches!(arg.as_str(), "-h" | "--help");
    if help_flag(command) {
        return Some(USAGE);
    }
    if !rest.iter().take_while(|arg| *arg != "--").any(help_flag) {
        return None;
    }

    match command.as_str() {
        "docs" => Some(
            "Usage: gitea-brain-query query docs TEXT [--limit N] [--path PATH] [--authority AUTHORITY]\n\
             \nAUTHORITY: current, historical, retired, reference, unclassified",
        ),
        "memory" => Some(
            "Usage: gitea-brain-query query memory TEXT [--limit N] [--path PATH] [--target ID] [--status STATUS] [--since YYYY-MM-DD]",
        ),
        "target" => Some("Usage: gitea-brain-query query target ID"),
        "targets" => Some("Usage: gitea-brain-query query targets ID [ID ...]"),
        "status" => Some("Usage: gitea-brain-query query status"),
        "read" => Some(
            "Usage: gitea-brain-query query read PATH --at REV --lines START:END\n\
             Usage: gitea-brain-query query read PATH --at REV --full\n\
             \nRanges are 1-based and inclusive, up to 100 lines. --full returns raw text up to 256 KiB.",
        ),
        "batch" => Some(
            "Usage: gitea-brain-query query batch --stdin\n\
             \nRead a JSON object with a requests array of 1–16 operations, up to 32 KiB.\n\
             Each item has an op field (docs, memory, target, targets, or read) and the operation's request fields.",
        ),
        "wait" => Some(
            "Usage: gitea-brain-query query wait --revision SHA --timeout 20s\n\
             \nTimeouts use s or ms and may be up to 300s.",
        ),
        _ => None,
    }
}

struct QueryClient {
    client: Client,
    url: Url,
    token: String,
    timeout: Duration,
}

impl QueryClient {
    fn from_env() -> Result<Self> {
        let invalid_timeout = || {
            QueryError::new(
                "invalid_configuration",
                "BRAIN_QUERY_TIMEOUT_MS must be between 1 and 60000",
            )
        };
        let timeout: u64 = env_setting("BRAIN_QUERY_TIMEOUT_MS", "900")?
            .parse()
            .map_err(|_| invalid_timeout())?;
        if !(1..=60000).contains(&timeout) {
            return Err(invalid_timeout().into());
        }
        let timeout = Duration::from_millis(timeout);
        let address = env_setting("BRAIN_QUERY_URL", "http://127.0.0.1:8080")?;
        let url = validated_url(&address).map_err(|_| {
            QueryError::new(
                "invalid_configuration",
                "BRAIN_QUERY_URL requires HTTPS or loopback HTTP without credentials, query, or fragment",
            )
        })?;
        let token = secret("BRAIN_QUERY_TOKEN").map_err(|_| {
            QueryError::new(
                "invalid_configuration",
                "set a valid BRAIN_QUERY_TOKEN environment variable",
            )
        })?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            // A validated loopback HTTP URL cannot reach HTTPS with redirects disabled.
            .tls_built_in_root_certs(url.scheme() == "https")
            .timeout(timeout)
            .build()
            .map_err(|_| {
                QueryError::new("invalid_configuration", "cannot initialize query client")
            })?;
        Ok(Self {
            client,
            url,
            token,
            timeout,
        })
    }

    async fn request(
        &self,
        endpoint: &str,
        payload: Option<Vec<u8>>,
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>> {
        let url = extend_url(self.url.clone(), ["v1", endpoint])?;
        let mut request = match payload {
            Some(body) => self
                .client
                .post(url)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body),
            None => self.client.get(url),
        };
        if let Some(timeout) = timeout {
            request = request.timeout(timeout.min(self.timeout));
        }
        let mut response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|error| QueryError::from_transport(&error))?;
        let status = response.status();
        let full_read = endpoint == "read-full";
        if full_read
            && status.is_success()
            && !response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.split(';').next() == Some("text/plain"))
        {
            return Err(QueryError::new(
                "invalid_response",
                "expected a plain-text source response",
            )
            .into());
        }
        let limit = if status.is_success() {
            if full_read {
                crate::index::MAX_FULL_READ_BYTES
            } else {
                MAX_REPLY_BYTES
            }
        } else {
            4096
        };
        let mut body = Vec::new();
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(_) if !status.is_success() => {
                    body.clear();
                    break;
                }
                Err(error) => return Err(QueryError::from_transport(&error).into()),
            };
            let remaining = limit - body.len();
            if status.is_success() && chunk.len() > remaining {
                return Err(QueryError::new(
                    "response_too_large",
                    "query response exceeded the size limit",
                )
                .into());
            }
            body.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
            if !status.is_success() && body.len() == limit {
                break;
            }
        }
        if !status.is_success() {
            return Err(QueryError::from_response(status, &body).into());
        }
        Ok(body)
    }

    async fn wait(&self, revision: &str, timeout: Duration) -> Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(QueryError::new(
                    "wait_timeout",
                    "timed out waiting for the requested revision",
                )
                .into());
            }

            match self.request("status", None, Some(remaining)).await {
                Ok(response) => {
                    let status: IndexStatus<'_> =
                        serde_json::from_slice(&response).map_err(|_| {
                            QueryError::new(
                                "invalid_response",
                                "invalid query service status response",
                            )
                        })?;
                    if status.ready_at(revision) {
                        return Ok(response);
                    }
                }
                Err(error)
                    if error
                        .downcast_ref::<QueryError>()
                        .is_some_and(|error| error.retryable) => {}
                Err(error) => return Err(error),
            }
            tokio::time::sleep(
                POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            )
            .await;
        }
    }
}

#[derive(Deserialize)]
struct IndexStatus<'a> {
    revision: Option<&'a str>,
    upstream_revision: Option<&'a str>,
    stale: bool,
    ready: bool,
}

impl IndexStatus<'_> {
    fn ready_at(&self, revision: &str) -> bool {
        self.ready
            && !self.stale
            && self.revision == Some(revision)
            && self.upstream_revision == Some(revision)
    }
}

fn env_setting(name: &'static str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(_) => Err(QueryError::new("invalid_configuration", name).into()),
    }
}

fn parse(args: &[String]) -> Result<Command> {
    let Some((command, rest)) = args.split_first() else {
        bail!("expected a query command");
    };
    let rest = match rest {
        [flag, rest @ ..] if flag == "--" => rest,
        _ => rest,
    };
    match (command.as_str(), rest) {
        ("docs" | "memory", [text, options @ ..]) => {
            let endpoint = if command == "docs" { "docs" } else { "memory" };
            Ok(Command::Request(
                endpoint,
                Some(parse_search(endpoint, text, options)?),
            ))
        }
        ("target", [id]) if valid_id(id) => {
            Ok(Command::Request("target", Some(json!({ "query": id }))))
        }
        ("targets", ids) if (1..=100).contains(&ids.len()) && ids.iter().all(|id| valid_id(id)) => {
            Ok(Command::Request("targets", Some(json!({ "queries": ids }))))
        }
        ("status", []) => Ok(Command::Request("status", None)),
        ("read", [path, options @ ..]) => {
            ensure!(safe_path(path), "source path must be repository-relative");
            let full_revision = match options {
                [at, revision, full] if at == "--at" && full == "--full" => Some(revision),
                [full, at, revision] if at == "--at" && full == "--full" => Some(revision),
                _ => None,
            };
            if let Some(revision) = full_revision {
                return Ok(Command::Request(
                    "read-full",
                    Some(json!({
                        "path": path,
                        "revision": parse_revision(revision)?,
                    })),
                ));
            }
            let (revision, lines) = required_options(
                options,
                "--at",
                "--lines",
                "expected PATH --at REV --lines START:END",
            )?;
            let revision = parse_revision(revision)?;
            let (start, end) = parse_lines(lines)?;
            Ok(Command::Request(
                "read",
                Some(json!({
                    "path": path,
                    "revision": revision,
                    "start_line": start,
                    "end_line": end,
                })),
            ))
        }
        ("batch", [flag]) if flag == "--stdin" => Ok(Command::Batch),
        ("wait", options) => {
            let (revision, timeout) = required_options(
                options,
                "--revision",
                "--timeout",
                "expected --revision SHA --timeout 20s",
            )?;
            Ok(Command::Wait {
                revision: parse_revision(revision)?,
                timeout: parse_timeout(timeout)?,
            })
        }
        _ => bail!("invalid query command or arguments; see gitea-brain-query query --help"),
    }
}

fn parse_search(endpoint: &str, text: &str, options: &[String]) -> Result<Value> {
    ensure!(
        !text.trim().is_empty() && text.len() <= 256,
        "query text must be 1 to 256 bytes"
    );
    let mut payload = Map::new();
    payload.insert("query".into(), json!(text));
    let pairs = options.chunks_exact(2);
    ensure!(
        pairs.remainder().is_empty(),
        "query options require a value"
    );
    for pair in pairs {
        let flag = pair[0].as_str();
        let value = pair[1].as_str();
        let (field, value) = match flag {
            "--limit" => {
                let limit: u8 = value.parse().context("--limit must be an integer")?;
                ensure!(
                    (1..=20).contains(&limit),
                    "--limit must be between 1 and 20"
                );
                ("limit", json!(limit))
            }
            "--path" => {
                ensure!(
                    safe_path(value.trim_end_matches('/')),
                    "--path must be repository-relative"
                );
                ("path", json!(value))
            }
            "--authority" if endpoint == "docs" => {
                ensure!(
                    matches!(
                        value,
                        "current" | "historical" | "retired" | "reference" | "unclassified"
                    ),
                    "--authority must be current, historical, retired, reference, or unclassified"
                );
                ("authority", json!(value))
            }
            "--target" if endpoint == "memory" => {
                ensure!(valid_id(value), "--target must be 1 to 256 bytes");
                ("target", json!(value))
            }
            "--status" if endpoint == "memory" => {
                ensure!(!value.trim().is_empty(), "--status must be nonempty");
                ("status", json!(value))
            }
            "--since" if endpoint == "memory" => {
                ensure!(
                    valid_date(value),
                    "--since must be a date in YYYY-MM-DD format"
                );
                ("since", json!(value))
            }
            _ => bail!("invalid search option; see gitea-brain-query query {endpoint} --help"),
        };
        ensure!(
            payload.insert(field.into(), value).is_none(),
            "a query option was specified more than once"
        );
    }
    payload.entry("limit").or_insert(json!(5));
    Ok(Value::Object(payload))
}

fn required_options<'a>(
    options: &'a [String],
    first: &str,
    second: &str,
    usage: &'static str,
) -> Result<(&'a str, &'a str)> {
    match options {
        [flag, left, other, right] if flag == first && other == second => Ok((left, right)),
        [flag, right, other, left] if flag == second && other == first => Ok((left, right)),
        _ => bail!(usage),
    }
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.trim().len() <= 256
}

fn parse_revision(revision: &str) -> Result<String> {
    ensure!(
        matches!(revision.len(), 40 | 64) && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "revision must be a full Git commit SHA"
    );
    Ok(revision.to_ascii_lowercase())
}

fn parse_lines(lines: &str) -> Result<(u32, u32)> {
    let (start, end) = lines.split_once(':').context("use START:END for --lines")?;
    let start: u32 = start
        .parse()
        .context("line numbers must be positive integers")?;
    let end: u32 = end
        .parse()
        .context("line numbers must be positive integers")?;
    ensure!(
        start > 0 && end >= start && end - start < 100,
        "--lines must contain 1 to 100 lines in ascending order"
    );
    Ok((start, end))
}

fn parse_timeout(value: &str) -> Result<Duration> {
    let (number, unit) = if let Some(number) = value.strip_suffix("ms") {
        (number, Duration::from_millis(1))
    } else if let Some(number) = value.strip_suffix('s') {
        (number, Duration::from_secs(1))
    } else {
        bail!("--timeout requires s or ms");
    };
    let amount = number
        .parse()
        .context("--timeout must be a positive integer")?;
    let timeout = unit.checked_mul(amount).context("--timeout is too large")?;
    ensure!(
        !timeout.is_zero() && timeout <= MAX_WAIT,
        "--timeout must be between 1ms and 300s"
    );
    Ok(timeout)
}

fn read_batch(input: impl Read) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    input
        .take(MAX_BATCH_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| QueryError::new("input_error", "cannot read batch input"))?;
    ensure!(
        body.len() as u64 <= MAX_BATCH_BYTES,
        "batch input exceeds 32 KiB"
    );
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct BatchInput<'a> {
        #[serde(borrow)]
        requests: Vec<&'a RawValue>,
    }
    let shape = "batch input must be a JSON object with a requests array";
    ensure!(
        body.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{'),
        shape
    );
    let input: BatchInput<'_> = serde_json::from_slice(&body).context(shape)?;
    ensure!(
        (1..=MAX_BATCH_REQUESTS).contains(&input.requests.len()),
        "batch input must contain 1 to 16 requests"
    );
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_results_keep_provenance_fields_and_bound_unicode_snippets() {
        let mut results = json!([
            {"op":"docs","result":[{"path":"guide.md","url":"https://example.org/guide.md","snippet":"é水αb"}]},
            {"op":"target","result":{"path":"target.yaml","name":null,"access":[{"path":"access.yaml","method":"ssh","url":"https://example.org/access.yaml"}]}},
            {"op":"read","error":"revision_mismatch","http_status":409},
        ]);
        compact_result(&mut results, 3);
        assert_eq!(
            results,
            json!([
                {"op":"docs","result":[{"path":"guide.md","snippet":"é水…"}]},
                {"op":"target","result":{"path":"target.yaml","access":[{"path":"access.yaml","method":"ssh"}]}},
                {"op":"read","error":"revision_mismatch","http_status":409},
            ])
        );
    }

    fn request(args: &[&str]) -> Result<(&'static str, Option<Value>)> {
        match parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())? {
            Command::Request(endpoint, payload) => Ok((endpoint, payload)),
            _ => bail!("expected a request"),
        }
    }

    #[test]
    fn search_flags_are_flat_and_operation_specific() -> Result<()> {
        assert_eq!(
            request(&["docs", "status"])?,
            ("docs", Some(json!({"query": "status", "limit": 5})))
        );
        assert_eq!(
            request(&[
                "docs",
                "status",
                "--authority",
                "historical",
                "--path",
                "docs"
            ])?,
            (
                "docs",
                Some(
                    json!({"query": "status", "limit": 5, "authority": "historical", "path": "docs"})
                )
            )
        );
        assert_eq!(
            request(&[
                "memory",
                "handoff notes",
                "--limit",
                "3",
                "--path",
                "notes",
                "--target",
                "ops",
                "--status",
                "active",
                "--since",
                "2026-12-01"
            ])?,
            (
                "memory",
                Some(
                    json!({"query": "handoff notes", "limit": 3, "path": "notes", "target": "ops", "status": "active", "since": "2026-12-01"})
                )
            )
        );
        assert!(request(&["docs", "status", "--limit", "21"]).is_err());
        assert!(request(&["docs", "status", "--target", "ops"]).is_err());
        assert!(request(&["docs", "status", "--path", "a", "--path", "b"]).is_err());
        assert!(request(&["memory", "status", "--since", "2026-02-29"]).is_err());
        Ok(())
    }

    #[test]
    fn read_pins_revision_and_bounds_the_inclusive_range() -> Result<()> {
        let revision = "A".repeat(40);
        assert_eq!(
            request(&[
                "read",
                "docs/file.md",
                "--lines",
                "2:101",
                "--at",
                &revision
            ])?,
            (
                "read",
                Some(json!({
                    "path": "docs/file.md",
                    "revision": revision.to_ascii_lowercase(),
                    "start_line": 2,
                    "end_line": 101
                }))
            )
        );
        assert!(
            request(&[
                "read",
                "docs/file.md",
                "--at",
                &revision,
                "--lines",
                "2:102"
            ])
            .is_err()
        );
        assert!(request(&["read", "docs/file.md", "--at", &revision, "--lines", "0:1"]).is_err());
        assert!(request(&["read", "docs/file.md", "--lines", "1:1"]).is_err());
        Ok(())
    }

    #[test]
    fn batch_bounds_the_whole_input_and_leaves_item_validation_to_the_server() -> Result<()> {
        let input =
            br#"{"requests":[{"op":"docs","query":"x"},{"op":"read","missing-field":true}]}"#;
        assert_eq!(read_batch(input.as_slice())?, input);
        assert!(read_batch(br#"[[{}]]"#.as_slice()).is_err());
        let empty = br#"{"requests":[]}"#;
        assert!(read_batch(empty.as_slice()).is_err());
        let too_many = json!({"requests": vec![Value::Null; 17]}).to_string();
        assert!(read_batch(too_many.as_bytes()).is_err());
        let too_large = vec![b' '; 32 * 1024 + 1];
        assert!(read_batch(too_large.as_slice()).is_err());
        Ok(())
    }

    #[test]
    fn wait_requires_an_exact_fresh_status_and_classifies_retryable_errors() -> Result<()> {
        let revision = "a".repeat(40);
        let mut status = IndexStatus {
            revision: Some(&revision),
            upstream_revision: Some(&revision),
            ready: true,
            stale: false,
        };
        assert!(status.ready_at(&revision));
        status.upstream_revision = Some("different");
        assert!(!status.ready_at(&revision));
        status.upstream_revision = Some(&revision);
        status.stale = true;
        assert!(!status.ready_at(&revision));
        status.stale = false;
        status.ready = false;
        assert!(!status.ready_at(&revision));

        assert_eq!(parse_timeout("20s")?, Duration::from_secs(20));
        assert_eq!(parse_timeout("50ms")?, Duration::from_millis(50));
        assert!(parse_timeout("0ms").is_err());
        assert!(parse_timeout("301s").is_err());

        let error =
            QueryError::from_response(StatusCode::UNAUTHORIZED, br#"{"error":"private_query"}"#);
        assert_eq!(error.code, "query_failed");
        assert_eq!(error.http_status, Some(StatusCode::UNAUTHORIZED));
        assert!(!error.retryable);
        assert!(QueryError::from_response(StatusCode::SERVICE_UNAVAILABLE, b"").retryable);
        Ok(())
    }

    #[test]
    fn each_query_command_has_local_help() {
        for command in [
            "docs", "memory", "target", "targets", "status", "read", "batch", "wait",
        ] {
            let args = [command.to_owned(), "--help".to_owned()];
            assert!(
                help(&args)
                    .unwrap()
                    .starts_with(&format!("Usage: gitea-brain-query query {command}"))
            );
        }
    }
}
