use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use rusqlite::{Connection, Transaction, params};
use serde::Deserialize;
use tempfile::NamedTempFile;
use yaml_serde::Value;

use crate::config::{Include, Sqlite, includes, safe_path};

use super::{Snapshot, memory, normalize};

const SCHEMA: &str = include_str!("schema.sql");

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub fn lock_index(path: &Path) -> Result<File> {
    std::fs::create_dir_all(parent_directory(path))?;
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(Path::new(&name))?;
    file.try_lock().context(
        "another process already owns this index (or the filesystem does not support locking)",
    )?;
    Ok(file)
}

fn stage_prefix(path: &Path) -> String {
    format!(
        ".{}-stage-",
        path.file_name().unwrap_or_default().to_string_lossy()
    )
}

pub fn clean_staging(path: &Path) -> Result<()> {
    let prefix = stage_prefix(path);
    for entry in parent_directory(path).read_dir()? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(&prefix) && entry.file_type()?.is_file()
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub struct Builder {
    file: NamedTempFile,
    writer: Connection,
}

pub struct Counts {
    pub documents: usize,
    pub systems: usize,
    pub memories: usize,
}

impl Builder {
    pub fn new(path: &Path) -> Result<Self> {
        let parent = parent_directory(path);
        let file = tempfile::Builder::new()
            .prefix(&stage_prefix(path))
            .tempfile_in(parent)?;
        let writer = Connection::open(file.path())?;
        writer.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA cache_size=-1024;",
        )?;
        writer.execute_batch(SCHEMA)?;
        Ok(Self { file, writer })
    }

    pub fn populate(
        &mut self,
        stream: &mut dyn Read,
        has_prefix: bool,
        include: &Include,
        identity: &str,
        revision: &str,
        indexed_at: i64,
    ) -> Result<Counts> {
        let tx = self.writer.transaction()?;
        let mut archive = tar::Archive::new(stream);
        let mut counts = Counts {
            documents: 0,
            systems: 0,
            memories: 0,
        };
        let mut access_count = 0;
        let mut document_metadata = None;
        let mut prefix = None;
        let mut body = Vec::new();
        for (index, entry) in archive.entries()?.enumerate() {
            ensure!(index < include.max_entries, "archive exceeds entry limit");
            let mut entry = entry?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let raw = entry.path_bytes();
            let Ok(path) = std::str::from_utf8(&raw) else {
                continue;
            };
            let path = if has_prefix {
                let (root, path) = path
                    .split_once('/')
                    .context("Gitea archive has no configured root prefix")?;
                let expected = prefix.get_or_insert_with(|| root.to_owned());
                ensure!(
                    root == expected && safe_path(root),
                    "Gitea archive has inconsistent root prefixes"
                );
                path
            } else {
                path
            };
            if !safe_path(path) {
                continue;
            }
            let scope = archive_scope(include, path);
            let Some(scope) = scope else { continue };
            let path = path.to_owned();
            if matches!(scope, Scope::MemoryRecords) {
                counts.memories += memory::insert_records(
                    &tx,
                    &mut entry,
                    &path,
                    include.max_file_bytes,
                    include.max_entries.saturating_sub(counts.memories),
                )?;
                continue;
            }
            let max_bytes = match scope {
                Scope::DocumentMetadata => include.max_document_metadata_bytes,
                _ => include.max_file_bytes,
            };
            if entry.size() > max_bytes as u64 {
                ensure!(
                    matches!(scope, Scope::Document | Scope::MemoryText),
                    "index metadata or catalog record exceeds size limit: {path}"
                );
                continue;
            }
            body.clear();
            body.reserve(entry.size() as usize);
            entry.read_to_end(&mut body)?;
            match scope {
                Scope::Document | Scope::MemoryText => {
                    let Ok(text) = std::str::from_utf8(&body) else {
                        continue;
                    };
                    let title = document_title(&path, text);
                    let docs_id = if matches!(scope, Scope::Document) {
                        counts.documents += 1;
                        Some(insert_doc(&tx, &path, title, text)?)
                    } else {
                        None
                    };
                    let memory_id = if is_memory_path(include, &path) {
                        ensure!(
                            counts.memories < include.max_entries,
                            "memory index exceeds record limit"
                        );
                        counts.memories += 1;
                        Some(memory::insert_text(&tx, &path, title, text)?)
                    } else {
                        None
                    };
                    tx.prepare_cached(
                        "INSERT INTO source(path, docs_id, memory_id) VALUES (?, ?, ?)",
                    )?
                    .execute(params![path, docs_id, memory_id])?;
                }
                Scope::DocumentMetadata => {
                    ensure!(
                        document_metadata.is_none(),
                        "multiple document metadata entries"
                    );
                    document_metadata = Some(
                        serde_json::from_slice::<DocumentMetadata>(&body)
                            .with_context(|| format!("invalid document metadata {path}"))?,
                    );
                }
                Scope::MemoryRecords => continue,
                Scope::System => {
                    insert_system(&tx, &path, &body)
                        .with_context(|| format!("invalid system record {path}"))?;
                    counts.systems += 1;
                }
                Scope::Access => {
                    insert_access(&tx, &path, &body)
                        .with_context(|| format!("invalid access record {path}"))?;
                    access_count += 1;
                }
            }
        }
        io::copy(archive.into_inner(), &mut io::sink())?;
        if let Some(path) = &include.document_metadata {
            let metadata = document_metadata
                .with_context(|| format!("configured document metadata is missing: {path}"))?;
            let mut authority = tx.prepare_cached(
                "UPDATE source SET authority = ? WHERE path = ? AND docs_id IS NOT NULL",
            )?;
            for doc in metadata.documents {
                if safe_path(&doc.path) {
                    authority.execute(params![
                        normalize_authority(doc.authority.as_deref()),
                        doc.path
                    ])?;
                }
            }
        }
        ensure!(
            include.systems.is_none() || counts.systems > 0,
            "configured system catalog has no indexable records"
        );
        ensure!(
            include.access.is_none() || access_count > 0,
            "configured access catalog has no indexable records"
        );
        ensure!(
            counts.documents + counts.systems + counts.memories > 0,
            "configured paths have no indexable content"
        );
        tx.execute("INSERT INTO docs(docs) VALUES('optimize')", [])?;
        if counts.memories > 0 {
            tx.execute("INSERT INTO memory(memory) VALUES('optimize')", [])?;
        }
        tx.execute(
            "INSERT INTO meta VALUES (?, ?, ?)",
            params![identity, revision, indexed_at],
        )?;
        tx.commit()?;
        Ok(counts)
    }

    pub fn publish(
        self,
        path: &Path,
        identity: &str,
        settings: &Sqlite,
        web: Option<&Url>,
    ) -> Result<Snapshot> {
        let result: String = self
            .writer
            .query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        ensure!(result == "ok", "SQLite integrity check failed");
        drop(self.writer);
        self.file.as_file().sync_all()?;
        let snapshot = Snapshot::open(self.file.path(), identity, settings, web)?
            .context("open completed index")?;
        self.file.persist(path).context("publish completed index")?;
        Ok(snapshot)
    }
}

enum Scope {
    Document,
    DocumentMetadata,
    MemoryText,
    MemoryRecords,
    System,
    Access,
}

fn archive_scope(include: &Include, path: &str) -> Option<Scope> {
    if include.document_metadata.as_deref() == Some(path) {
        return Some(Scope::DocumentMetadata);
    }
    let extension = path.rsplit_once('.')?.1;
    match extension.to_ascii_lowercase().as_str() {
        "md" | "markdown" | "txt" | "rst" | "adoc"
            if include.documents.iter().any(|root| includes(root, path)) =>
        {
            Some(Scope::Document)
        }
        "md" | "markdown" | "txt" | "rst" | "adoc" if is_memory_path(include, path) => {
            Some(Scope::MemoryText)
        }
        "jsonl" | "ndjson" if is_memory_path(include, path) => Some(Scope::MemoryRecords),
        "yaml" | "yml" | "json"
            if include
                .systems
                .as_ref()
                .is_some_and(|root| includes(root, path)) =>
        {
            Some(Scope::System)
        }
        "yaml" | "yml" | "json"
            if include
                .access
                .as_ref()
                .is_some_and(|root| includes(root, path)) =>
        {
            Some(Scope::Access)
        }
        _ => None,
    }
}

fn is_memory_path(include: &Include, path: &str) -> bool {
    include.memory.iter().any(|root| includes(root, path))
}

fn document_title<'a>(path: &'a str, body: &'a str) -> &'a str {
    let fallback = path.rsplit('/').next().unwrap_or(path);
    let title = body
        .lines()
        .find_map(|line| line.strip_prefix("# "))
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(fallback);
    title
        .char_indices()
        .nth(180)
        .map_or(title, |(end, _)| &title[..end])
}

fn insert_doc(tx: &Transaction<'_>, path: &str, title: &str, body: &str) -> Result<i64> {
    tx.prepare_cached("INSERT INTO docs VALUES (?, ?, ?)")?
        .execute(params![title, path, body])?;
    Ok(tx.last_insert_rowid())
}

#[derive(Deserialize)]
struct DocumentMetadata {
    documents: Vec<DocumentAuthority>,
}

#[derive(Deserialize)]
struct DocumentAuthority {
    path: String,
    authority: Option<String>,
}

fn normalize_authority(authority: Option<&str>) -> &'static str {
    match authority
        .and_then(|label| {
            label
                .trim()
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .next()
        })
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("canonical" | "current") => "current",
        Some("historical") => "historical",
        Some("retired") => "retired",
        Some("reference") => "reference",
        _ => "unclassified",
    }
}

fn insert_system(tx: &Transaction<'_>, path: &str, body: &[u8]) -> Result<()> {
    let item: Value = yaml_serde::from_slice(body)?;
    let meta = &item["metadata"];
    let spec = &item["spec"];
    let status = &item["status"];
    let id = string(&meta["id"]).context("metadata.id is required")?;
    let name = string(&meta["name"]);
    tx.prepare_cached("INSERT INTO target VALUES (?, ?, ?, ?, ?, ?, ?, ?)")?
        .execute(params![
            id,
            path,
            name,
            string(&meta["status"]),
            string(&spec["type"]),
            string(&spec["cluster"]),
            string(&spec["namespace"]),
            string(&status["last_verified"]),
        ])?;

    let mut aliases = tx.prepare_cached("INSERT OR IGNORE INTO alias VALUES (?, ?)")?;
    for alias in [Some(id), name].into_iter().flatten().chain(
        spec["aliases"]
            .as_sequence()
            .into_iter()
            .flatten()
            .filter_map(string),
    ) {
        let key = normalize(alias);
        if !key.is_empty() {
            aliases.execute(params![key, id])?;
        }
    }
    Ok(())
}

fn insert_access(tx: &Transaction<'_>, path: &str, body: &[u8]) -> Result<()> {
    let item: Value = yaml_serde::from_slice(body)?;
    let spec = &item["spec"];
    let target = string(&spec["target"]).context("spec.target is required")?;
    tx.prepare_cached("INSERT INTO access VALUES (?, ?, ?)")?
        .execute(params![normalize(target), path, string(&spec["method"])])?;
    Ok(())
}

fn string(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Lookup;

    #[test]
    fn published_snapshot_keeps_its_original_inode() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("index.sqlite3");
        let _lock = lock_index(&path)?;
        assert!(lock_index(&path).is_err());
        let settings = Sqlite::default();
        let publish = |revision, id| -> Result<Snapshot> {
            let builder = Builder::new(&path)?;
            builder
                .writer
                .execute("INSERT INTO meta VALUES ('fixture', ?, 1)", [revision])?;
            builder.writer.execute(
                "INSERT INTO target(id, path) VALUES (?, 'catalog/system.yaml')",
                [id],
            )?;
            builder.publish(&path, "fixture", &settings, None)
        };
        let old = publish("first", "old-id")?;
        let new = publish("second", "new-id")?;
        assert!(matches!(old.target("old-id", None)?, Lookup::Found(_)));
        assert!(matches!(old.target("new-id", None)?, Lookup::Missing));
        assert!(matches!(new.target("new-id", None)?, Lookup::Found(_)));
        assert!(Snapshot::open(&path, "another-source", &settings, None)?.is_none());
        Ok(())
    }
}
