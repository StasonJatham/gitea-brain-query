use std::{
    env,
    io::{self, Read, Write},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{blocking::Client, header};
use serde_json::{Value, json, value::RawValue};

use crate::config::{extend_url, secret, validated_url};

pub const USAGE: &str = "Usage:
  gitea-brain-query serve CONFIG.toml
  gitea-brain-query CONFIG.toml
  gitea-brain-query query docs TEXT [--limit N]
  gitea-brain-query query memory TEXT [--limit N]
  gitea-brain-query query target ID
  gitea-brain-query query targets ID [ID ...]
  gitea-brain-query query status

Query settings:
  BRAIN_QUERY_URL         Service URL (default http://127.0.0.1:8080)
  BRAIN_QUERY_TOKEN       Query service bearer token
  BRAIN_QUERY_TIMEOUT_MS  Request timeout (default 900 ms)";

const MAX_REPLY_BYTES: u64 = 16 * 1024 * 1024;

pub fn query(args: Vec<String>) -> Result<()> {
    if args
        .first()
        .is_none_or(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!("{USAGE}");
        return Ok(());
    }
    let (endpoint, payload) = parse(&args)?;
    let address = env_setting("BRAIN_QUERY_URL", "http://127.0.0.1:8080")?;
    let token = secret("BRAIN_QUERY_TOKEN")?;
    let timeout: u64 = env_setting("BRAIN_QUERY_TIMEOUT_MS", "900")?
        .parse()
        .context("BRAIN_QUERY_TIMEOUT_MS must be an integer")?;
    ensure!(
        (1..=60000).contains(&timeout),
        "BRAIN_QUERY_TIMEOUT_MS must be between 1 and 60000"
    );
    let url = extend_url(validated_url(&address)?, ["v1", endpoint])?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_millis(timeout))
        .build()
        .context("initialize query HTTP client")?;
    let request = match payload {
        Some(body) => client
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body)?),
        None => client.get(url),
    };
    let response = request
        .bearer_auth(token)
        .send()
        .context("contact the query service")?;
    let status = response.status();
    let mut body = Vec::new();
    response
        .take(MAX_REPLY_BYTES + 1)
        .read_to_end(&mut body)
        .context("read query response")?;
    ensure!(
        body.len() as u64 <= MAX_REPLY_BYTES,
        "query response exceeded the size limit"
    );
    if !status.is_success() {
        let detail = serde_json::from_slice::<Value>(&body).ok();
        let code = detail
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            .filter(|value| {
                value.len() <= 80
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
            .unwrap_or("query_failed");
        bail!("query service returned {status} ({code})");
    }
    let raw: &RawValue =
        serde_json::from_slice(&body).context("invalid JSON from query service")?;
    let mut output = io::stdout().lock();
    writeln!(output, "{}", raw.get()).context("write JSON query output")?;
    Ok(())
}

fn env_setting(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error).with_context(|| format!("read {name}")),
    }
}

fn parse(args: &[String]) -> Result<(&'static str, Option<Value>)> {
    let Some((command, rest)) = args.split_first() else {
        bail!("expected a query command");
    };
    match (command.as_str(), rest) {
        ("docs" | "memory", [text, options @ ..]) => {
            ensure!(
                !text.trim().is_empty() && text.len() <= 256,
                "query text must be 1 to 256 bytes"
            );
            let limit = match options {
                [] => 5,
                [flag, limit] if flag == "--limit" => {
                    let limit: u8 = limit.parse().context("--limit must be an integer")?;
                    ensure!(
                        (1..=20).contains(&limit),
                        "--limit must be between 1 and 20"
                    );
                    limit
                }
                _ => bail!("expected TEXT [--limit N]"),
            };
            let endpoint = if command == "docs" { "docs" } else { "memory" };
            Ok((endpoint, Some(json!({ "query": text, "limit": limit }))))
        }
        ("target", [id]) if valid_id(id) => Ok(("target", Some(json!({ "query": id })))),
        ("targets", ids) if (1..=100).contains(&ids.len()) && ids.iter().all(|id| valid_id(id)) => {
            Ok(("targets", Some(json!({ "queries": ids }))))
        }
        ("status", []) => Ok(("status", None)),
        _ => bail!("invalid query command or arguments; see gitea-brain-query query --help"),
    }
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.trim().len() <= 256
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_query_accepts_bounded_results() -> Result<()> {
        let args = ["memory", "handoff notes", "--limit", "3"].map(str::to_owned);
        assert_eq!(
            parse(&args)?,
            (
                "memory",
                Some(json!({ "query": "handoff notes", "limit": 3 }))
            )
        );
        let invalid = ["docs", "status", "--limit", "21"].map(str::to_owned);
        assert!(parse(&invalid).is_err());
        Ok(())
    }
}
