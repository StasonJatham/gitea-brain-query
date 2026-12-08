use std::io::{BufRead, BufReader, Read};

use anyhow::{Context, Result, ensure};
use rusqlite::{Transaction, params};
use serde_json::Value;

pub fn insert_text(tx: &Transaction<'_>, path: &str, title: &str, body: &str) -> Result<()> {
    tx.prepare_cached("INSERT INTO memory VALUES (?, ?, ?, NULL)")?
        .execute(params![title, path, body])?;
    Ok(())
}

pub fn insert_records(
    tx: &Transaction<'_>,
    stream: impl Read,
    path: &str,
    max_record_bytes: usize,
    max_records: usize,
) -> Result<usize> {
    let mut reader = BufReader::new(stream);
    let mut record = Vec::new();
    let mut records = 0;
    let mut line = 0_i64;
    let mut insert = tx.prepare_cached("INSERT INTO memory VALUES (?, ?, ?, ?)")?;
    loop {
        record.clear();
        // Leave space for CRLF without allowing an unbounded line allocation.
        if reader
            .by_ref()
            .take(max_record_bytes as u64 + 2)
            .read_until(b'\n', &mut record)?
            == 0
        {
            return Ok(records);
        }
        line += 1;
        let bytes = record.strip_suffix(b"\n").unwrap_or(&record);
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        ensure!(
            bytes.len() <= max_record_bytes,
            "memory record exceeds size limit: {path}:{line}"
        );
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        ensure!(records < max_records, "memory index exceeds record limit");
        let value: Value = serde_json::from_slice(bytes)
            .with_context(|| format!("invalid JSON memory record {path}:{line}"))?;
        ensure!(
            value.is_object(),
            "memory record must be a JSON object: {path}:{line}"
        );
        let title = value["title"]
            .as_str()
            .filter(|title| !title.trim().is_empty())
            .or_else(|| value["id"].as_str().filter(|id| !id.trim().is_empty()))
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
        let title = title
            .char_indices()
            .nth(180)
            .map_or(title, |(end, _)| &title[..end]);
        let mut text = String::new();
        for field in [
            "id",
            "summary",
            "text",
            "content",
            "description",
            "finding",
            "result",
            "action",
            "type",
            "status",
            "scope",
            "target",
            "targets",
            "topic",
            "tags",
            "symptom",
            "root_cause",
            "resolution",
            "verification",
            "prevention",
            "lessons",
        ] {
            let item = &value[field];
            if let Some(value) = item.as_str() {
                text.push_str(value);
                text.push('\n');
            } else if let Some(values) = item.as_array() {
                for value in values.iter().filter_map(Value::as_str) {
                    text.push_str(value);
                    text.push('\n');
                }
            }
        }
        insert.execute(params![title, path, text, line])?;
        records += 1;
    }
}
