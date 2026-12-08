use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, Read},
    num::NonZeroUsize,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use lru::LruCache;
use reqwest::Url;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use tempfile::NamedTempFile;
use yaml_serde::Value;

use crate::config::{Include, Sqlite, extend_url, includes, safe_path};
use crate::{memory, rank::TermScores};

const SCHEMA: &str = "
    CREATE TABLE meta (identity TEXT NOT NULL, revision TEXT NOT NULL, indexed_at INTEGER NOT NULL) STRICT;
    CREATE VIRTUAL TABLE docs USING fts5(title, path, body, tokenize='unicode61 remove_diacritics 2');
    CREATE VIRTUAL TABLE memory USING fts5(title, path, body, line UNINDEXED, tokenize='unicode61 remove_diacritics 2');
    CREATE TABLE target (
        id TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT, status TEXT, kind TEXT,
        cluster TEXT, namespace TEXT, verified_at TEXT
    ) WITHOUT ROWID, STRICT;
    CREATE TABLE alias (name TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(name, id)) WITHOUT ROWID, STRICT;
    CREATE TABLE access (
        target TEXT NOT NULL, path TEXT NOT NULL, method TEXT,
        PRIMARY KEY(target, path)
    ) WITHOUT ROWID, STRICT;
";

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub enum Corpus {
    Docs,
    Memory,
}

pub type SearchKey = (String, u8, Corpus);

type SearchCache = Mutex<LruCache<SearchKey, HotResult>>;

struct HotResult {
    response: Arc<RawValue>,
    touched: Instant,
}

pub struct Snapshot {
    targets: TargetIndex,
    rank: TermScores,
    search_readers: Vec<Mutex<Connection>>,
    next_reader: AtomicUsize,
    search_cache: Option<SearchCache>,
    hot_cache_age: Duration,
    pub checkpoint_at: i64,
    pub revision: String,
    pub indexed_at: i64,
}

#[derive(Serialize)]
struct Document {
    title: String,
    path: String,
    snippet: String,
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<i64>,
}

#[derive(Serialize)]
struct Target {
    id: String,
    name: Option<String>,
    status: Option<String>,
    kind: Option<String>,
    cluster: Option<String>,
    namespace: Option<String>,
    verified_at: Option<String>,
    path: String,
    url: Option<String>,
    access: Vec<Access>,
}

#[derive(Serialize)]
struct Access {
    path: String,
    method: Option<String>,
    url: Option<String>,
}

pub enum Lookup {
    Found(Arc<RawValue>),
    Missing,
    Ambiguous,
}

enum TargetIndex {
    Memory(CachedTargets),
    Disk(Mutex<Connection>),
}

struct CachedTargets {
    ids: HashMap<String, usize>,
    aliases: HashMap<String, Option<usize>>,
    values: Vec<Arc<RawValue>>,
}

impl CachedTargets {
    fn load(reader: &Connection, web: Option<&Url>, revision: &str) -> Result<Option<Self>> {
        const MAX_TARGETS: usize = 1024;
        const MAX_ALIASES: usize = 4096;
        const MAX_VALUE_BYTES: usize = 2 * 1024 * 1024;

        let mut statement = reader.prepare("SELECT id FROM target LIMIT ?")?;
        let ids = statement
            .query_map([(MAX_TARGETS + 1) as i64], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ids.len() > MAX_TARGETS {
            return Ok(None);
        }
        let mut values = Vec::with_capacity(ids.len());
        let mut ids_by_name = HashMap::with_capacity(ids.len());
        let mut value_bytes = 0;
        for id in ids {
            let Lookup::Found(value) = Snapshot::read_target(reader, &id, web, revision)? else {
                anyhow::bail!("target disappeared during immutable index load");
            };
            value_bytes += value.get().len();
            if value_bytes > MAX_VALUE_BYTES {
                return Ok(None);
            }
            ids_by_name.insert(id, values.len());
            values.push(value);
        }

        let mut statement = reader.prepare("SELECT name, id FROM alias LIMIT ?")?;
        let mut rows = statement.query([(MAX_ALIASES + 1) as i64])?;
        let mut aliases = HashMap::new();
        let mut total_aliases = 0;
        while let Some(row) = rows.next()? {
            total_aliases += 1;
            if total_aliases > MAX_ALIASES {
                return Ok(None);
            }
            let name: String = row.get(0)?;
            let id: String = row.get(1)?;
            let index = ids_by_name
                .get(&id)
                .copied()
                .context("alias points to a missing target")?;
            aliases
                .entry(name)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(index));
        }
        Ok(Some(Self {
            ids: ids_by_name,
            aliases,
            values,
        }))
    }

    fn lookup(&self, query: &str) -> Lookup {
        if let Some(&index) = self.ids.get(query) {
            return Lookup::Found(Arc::clone(&self.values[index]));
        }
        match self.aliases.get(&normalize(query)) {
            Some(Some(index)) => Lookup::Found(Arc::clone(&self.values[*index])),
            Some(None) => Lookup::Ambiguous,
            None => Lookup::Missing,
        }
    }
}

impl Snapshot {
    pub fn open(
        path: &Path,
        identity: &str,
        settings: &Sqlite,
        web: Option<&Url>,
    ) -> Result<Option<Self>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let mut uri = Url::from_file_path(path.canonicalize()?)
            .map_err(|()| anyhow::anyhow!("could not construct SQLite file URI"))?;
        uri.set_query(Some("mode=ro&immutable=1"));
        let reader = open_reader(&uri, settings)?;
        let (stored_identity, revision, indexed_at): (String, String, i64) = reader.query_row(
            "SELECT identity, revision, indexed_at FROM meta",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if stored_identity != identity {
            return Ok(None);
        }
        let search_readers = (0..settings.search_readers)
            .map(|_| {
                let reader = open_reader(&uri, settings)?;
                reader.pragma_update(None, "query_only", true)?;
                Ok(Mutex::new(reader))
            })
            .collect::<Result<_>>()?;
        let checkpoint_at = std::fs::metadata(path)?
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let rank = TermScores::load(&reader, settings.rank_cache_mib).unwrap_or_else(|error| {
            eprintln!("term score cache unavailable; using SQLite ranking: {error:#}");
            TermScores::default()
        });
        reader.pragma_update(None, "query_only", true)?;
        let targets = match CachedTargets::load(&reader, web, &revision)? {
            Some(cache) => TargetIndex::Memory(cache),
            None => TargetIndex::Disk(Mutex::new(reader)),
        };
        Ok(Some(Self {
            targets,
            rank,
            search_readers,
            next_reader: AtomicUsize::new(0),
            search_cache: NonZeroUsize::new(settings.search_cache_entries)
                .map(|size| Mutex::new(LruCache::new(size))),
            hot_cache_age: Duration::from_secs(settings.hot_cache_seconds),
            checkpoint_at,
            revision,
            indexed_at,
        }))
    }

    pub fn search(
        &self,
        key: SearchKey,
        web: Option<&Url>,
        deadline: Instant,
    ) -> Result<Arc<RawValue>> {
        let (_, limit, corpus) = key;
        if let Some(result) = self.cached(&key) {
            return Ok(result);
        }
        let precomputed = match corpus {
            Corpus::Docs => self.rank.top(&key.0, limit, deadline),
            Corpus::Memory => None,
        };
        let mut reader = self.search_reader()?;
        if let Some(result) = self.cached(&key) {
            return Ok(result);
        }
        if Instant::now() >= deadline {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
                None,
            )
            .into());
        }
        reader.progress_handler(1_000, Some(move || Instant::now() >= deadline))?;
        let result = (|| -> Result<Vec<Document>> {
            let (sql, selector, final_limit) = match (corpus, &precomputed) {
                (Corpus::Memory, _) => (
                    "WITH best(rowid, score) AS MATERIALIZED (
                        SELECT rowid, bm25(memory, 5.0, 3.0, 1.0, 0.0) AS score
                        FROM memory WHERE memory MATCH ?1
                        ORDER BY score, rowid LIMIT ?2
                     )
                     SELECT memory.title, memory.path,
                            substr(snippet(memory, 2, '', '', '…', 20), 1, 320), memory.line
                     FROM best CROSS JOIN memory WHERE memory.rowid = best.rowid AND memory MATCH ?1
                     ORDER BY best.score, best.rowid",
                    rusqlite::types::Value::Integer(i64::from(limit)),
                    None,
                ),
                (Corpus::Docs, Some(candidates)) if candidates.rescore => (
                    "WITH best(rowid, score) AS MATERIALIZED (
                        SELECT rowid, bm25(docs, 5.0, 3.0, 1.0) AS score
                        FROM docs WHERE docs MATCH ?1
                          AND +rowid IN (SELECT value FROM json_each(?2))
                        ORDER BY score, rowid LIMIT ?3
                     )
                     SELECT docs.title, docs.path, substr(snippet(docs, 2, '', '', '…', 20), 1, 320)
                     FROM best CROSS JOIN docs WHERE docs.rowid = best.rowid AND docs MATCH ?1
                     ORDER BY best.score, best.rowid",
                    rusqlite::types::Value::Text(serde_json::to_string(&candidates.rowids)?),
                    Some(limit),
                ),
                (Corpus::Docs, Some(candidates)) => (
                    "WITH best(rowid, seq) AS (SELECT value, CAST(key AS INTEGER) FROM json_each(?2))
                     SELECT docs.title, docs.path, substr(snippet(docs, 2, '', '', '…', 20), 1, 320)
                     FROM best CROSS JOIN docs WHERE docs.rowid = best.rowid AND docs MATCH ?1
                     ORDER BY best.seq",
                    rusqlite::types::Value::Text(serde_json::to_string(&candidates.rowids)?),
                    None,
                ),
                (Corpus::Docs, None) => (
                    "WITH best(rowid, score) AS MATERIALIZED (
                        SELECT rowid, bm25(docs, 5.0, 3.0, 1.0) AS score
                        FROM docs WHERE docs MATCH ?1
                        ORDER BY score, rowid LIMIT ?2
                     )
                     SELECT docs.title, docs.path, substr(snippet(docs, 2, '', '', '…', 20), 1, 320)
                     FROM best CROSS JOIN docs WHERE docs.rowid = best.rowid AND docs MATCH ?1
                     ORDER BY best.score, best.rowid",
                    rusqlite::types::Value::Integer(i64::from(limit)),
                    None,
                ),
            };
            let mut statement = reader.prepare_cached(sql)?;
            let decode = |row: &rusqlite::Row<'_>| {
                Ok(Document {
                    title: row.get(0)?,
                    path: row.get(1)?,
                    snippet: row.get(2)?,
                    url: None,
                    line: match corpus {
                        Corpus::Docs => None,
                        Corpus::Memory => row.get(3)?,
                    },
                })
            };
            let mut documents = match final_limit {
                Some(limit) => statement
                    .query_map(params![key.0, selector, limit], decode)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => statement
                    .query_map(params![key.0, selector], decode)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            };
            for doc in &mut documents {
                doc.url = link(web, &self.revision, &doc.path)?;
                if let (Some(url), Some(line)) = (&mut doc.url, doc.line) {
                    use std::fmt::Write as _;
                    write!(url, "#L{line}")?;
                }
            }
            Ok(documents)
        })();
        reader.progress_handler(0, None::<fn() -> bool>)?;
        let result = Arc::from(to_raw_value(&result?)?);
        if limit <= 5
            && let Some(cache) = &self.search_cache
            && let Ok(mut cache) = cache.lock()
        {
            cache.put(
                key,
                HotResult {
                    response: Arc::clone(&result),
                    touched: Instant::now(),
                },
            );
        }
        Ok(result)
    }

    pub fn cached(&self, key: &SearchKey) -> Option<Arc<RawValue>> {
        let mut cache = self.search_cache.as_ref()?.lock().ok()?;
        let hit = cache.get_mut(key)?;
        if hit.touched.elapsed() >= self.hot_cache_age {
            cache.pop(key);
            return None;
        }
        hit.touched = Instant::now();
        Some(Arc::clone(&hit.response))
    }

    pub fn evict_idle_results(&self) {
        if let Some(cache) = &self.search_cache
            && let Ok(mut cache) = cache.lock()
        {
            while cache
                .peek_lru()
                .is_some_and(|(_, hit)| hit.touched.elapsed() >= self.hot_cache_age)
            {
                cache.pop_lru();
            }
        }
    }

    fn search_reader(&self) -> Result<MutexGuard<'_, Connection>> {
        let start = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.search_readers.len();
        for offset in 0..self.search_readers.len() {
            let slot = (start + offset) % self.search_readers.len();
            match self.search_readers[slot].try_lock() {
                Ok(reader) => return Ok(reader),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Poisoned(_)) => anyhow::bail!("index search reader unavailable"),
            }
        }
        self.search_readers[start]
            .lock()
            .map_err(|_| anyhow::anyhow!("index search reader unavailable"))
    }

    pub fn targets_are_cached(&self) -> bool {
        matches!(self.targets, TargetIndex::Memory(_))
    }

    pub fn target(&self, query: &str, web: Option<&Url>) -> Result<Lookup> {
        match &self.targets {
            TargetIndex::Memory(targets) => Ok(targets.lookup(query)),
            TargetIndex::Disk(reader) => {
                let reader = reader
                    .lock()
                    .map_err(|_| anyhow::anyhow!("target reader unavailable"))?;
                Self::read_target(&reader, query, web, &self.revision)
            }
        }
    }

    pub fn targets(&self, queries: &[String], web: Option<&Url>) -> Result<Vec<Lookup>> {
        match &self.targets {
            TargetIndex::Memory(targets) => {
                Ok(queries.iter().map(|query| targets.lookup(query)).collect())
            }
            TargetIndex::Disk(reader) => {
                let reader = reader
                    .lock()
                    .map_err(|_| anyhow::anyhow!("target reader unavailable"))?;
                queries
                    .iter()
                    .map(|query| Self::read_target(&reader, query, web, &self.revision))
                    .collect()
            }
        }
    }

    fn read_target(
        reader: &Connection,
        query: &str,
        web: Option<&Url>,
        revision: &str,
    ) -> Result<Lookup> {
        let mut statement = reader.prepare_cached(
            "SELECT id, path, name, status, kind, cluster, namespace, verified_at FROM target WHERE id = ?",
        )?;
        let record = |row: &rusqlite::Row<'_>| {
            Ok(Target {
                id: row.get(0)?,
                path: row.get(1)?,
                name: row.get(2)?,
                status: row.get(3)?,
                kind: row.get(4)?,
                cluster: row.get(5)?,
                namespace: row.get(6)?,
                verified_at: row.get(7)?,
                url: None,
                access: Vec::new(),
            })
        };
        let mut target = match statement.query_row([query], record).optional()? {
            Some(target) => target,
            None => {
                let mut aliases =
                    reader.prepare_cached("SELECT id FROM alias WHERE name = ? LIMIT 2")?;
                let ids = aliases
                    .query_map([normalize(query)], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                match ids.as_slice() {
                    [] => return Ok(Lookup::Missing),
                    [id] => statement.query_row([id], record)?,
                    _ => return Ok(Lookup::Ambiguous),
                }
            }
        };
        target.url = link(web, revision, &target.path)?;
        let mut access = reader.prepare_cached(
            "SELECT path, method FROM access WHERE target = ? ORDER BY path LIMIT 20",
        )?;
        let rows = access.query_map([normalize(&target.id)], |row| {
            Ok(Access {
                path: row.get(0)?,
                method: row.get(1)?,
                url: None,
            })
        })?;
        for entry in rows {
            let mut entry = entry?;
            entry.url = link(web, revision, &entry.path)?;
            target.access.push(entry);
        }
        Ok(Lookup::Found(Arc::from(to_raw_value(&target)?)))
    }
}

fn open_reader(uri: &Url, settings: &Sqlite) -> Result<Connection> {
    let reader = Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    reader.pragma_update(None, "cache_size", -(settings.cache_kib as i64))?;
    reader.pragma_update(None, "mmap_size", settings.mmap_mib as i64 * 1024 * 1024)?;
    reader.pragma_update(None, "temp_store", 2)?;
    reader.set_prepared_statement_cache_capacity(8);
    Ok(reader)
}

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
            if entry.size() > include.max_file_bytes as u64 {
                ensure!(
                    matches!(scope, Scope::Document | Scope::MemoryText),
                    "catalog record exceeds size limit: {path}"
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
                    if matches!(scope, Scope::Document) {
                        insert_doc(&tx, &path, title, text)?;
                        counts.documents += 1;
                    }
                    if is_memory_path(include, &path) {
                        ensure!(
                            counts.memories < include.max_entries,
                            "memory index exceeds record limit"
                        );
                        memory::insert_text(&tx, &path, title, text)?;
                        counts.memories += 1;
                    }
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
    MemoryText,
    MemoryRecords,
    System,
    Access,
}

fn archive_scope(include: &Include, path: &str) -> Option<Scope> {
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

fn insert_doc(tx: &Transaction<'_>, path: &str, title: &str, body: &str) -> Result<()> {
    tx.prepare_cached("INSERT INTO docs VALUES (?, ?, ?)")?
        .execute(params![title, path, body])?;
    Ok(())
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

fn link(web: Option<&Url>, revision: &str, path: &str) -> Result<Option<String>> {
    web.map(|url| {
        extend_url(
            url.clone(),
            ["src", "commit", revision]
                .into_iter()
                .chain(path.split('/')),
        )
        .map(|url| url.to_string())
    })
    .transpose()
}

fn normalize(input: &str) -> String {
    let mut normalized = String::with_capacity(input.len());
    for part in input
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
    {
        if !normalized.is_empty() {
            normalized.push('-');
        }
        if part.is_ascii() {
            let offset = normalized.len();
            normalized.push_str(part);
            normalized[offset..].make_ascii_lowercase();
        } else {
            normalized.push_str(&part.to_lowercase());
        }
    }
    normalized
}

pub fn search_terms(query: &str) -> Option<String> {
    let mut expression = String::with_capacity(query.len());
    for (index, word) in query
        .split_whitespace()
        .map(|word| word.trim_matches(|ch: char| !ch.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .enumerate()
    {
        if index == 12 {
            return None;
        }
        if index > 0 {
            expression.push_str(" AND ");
        }
        expression.push('"');
        for ch in word.chars() {
            if ch == '"' {
                expression.push('"');
            }
            expression.push(ch.to_ascii_lowercase());
        }
        expression.push('"');
    }
    (!expression.is_empty()).then_some(expression)
}

pub fn deadline(timeout_ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(timeout_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_terms_are_quoted_and_canonicalized() {
        assert_eq!(
            search_terms("Cluster SERVICE"),
            Some("\"cluster\" AND \"service\"".into())
        );
        assert_eq!(
            search_terms("port\"forward"),
            Some("\"port\"\"forward\"".into())
        );
        assert_eq!(search_terms("* - ,"), None);
    }

    #[test]
    fn idle_hot_entries_are_evicted() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("index.sqlite3");
        let settings = Sqlite {
            hot_cache_seconds: 1,
            ..Sqlite::default()
        };
        let builder = Builder::new(&path)?;
        builder
            .writer
            .execute("INSERT INTO meta VALUES ('fixture', 'revision', 1)", [])?;
        let snapshot = builder.publish(&path, "fixture", &settings, None)?;
        let cache = snapshot
            .search_cache
            .as_ref()
            .context("missing search cache")?;
        let old = ("old".to_owned(), 5, Corpus::Docs);
        let fresh = ("fresh".to_owned(), 5, Corpus::Docs);
        {
            let mut cache = cache.lock().expect("lock test cache");
            cache.put(
                old.clone(),
                HotResult {
                    response: Arc::from(to_raw_value(&Vec::<u8>::new())?),
                    touched: Instant::now() - Duration::from_secs(2),
                },
            );
            cache.put(
                fresh.clone(),
                HotResult {
                    response: Arc::from(to_raw_value(&Vec::<u8>::new())?),
                    touched: Instant::now(),
                },
            );
        }
        snapshot.evict_idle_results();
        assert!(snapshot.cached(&old).is_none());
        assert!(snapshot.cached(&fresh).is_some());
        Ok(())
    }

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
