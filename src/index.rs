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
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use tempfile::NamedTempFile;
use yaml_serde::Value;

use crate::config::{Include, Sqlite, extend_url, includes, safe_path};
use crate::{memory, rank::TermScores};

const SCHEMA: &str = "
    CREATE TABLE meta (identity TEXT NOT NULL, revision TEXT NOT NULL, indexed_at INTEGER NOT NULL) STRICT;
    CREATE VIRTUAL TABLE docs USING fts5(title, path, body, tokenize='unicode61 remove_diacritics 2');
    CREATE VIRTUAL TABLE memory USING fts5(title, path, body, line UNINDEXED, tokenize='unicode61 remove_diacritics 2');
    CREATE TABLE source (
        path TEXT PRIMARY KEY, docs_id INTEGER UNIQUE, memory_id INTEGER,
        authority TEXT NOT NULL DEFAULT 'unclassified'
    ) WITHOUT ROWID, STRICT;
    CREATE TABLE memory_metadata (
        record INTEGER PRIMARY KEY, status TEXT COLLATE NOCASE, date TEXT, targets TEXT
    ) STRICT;
    CREATE TABLE memory_target (
        target TEXT NOT NULL COLLATE NOCASE, record INTEGER NOT NULL,
        PRIMARY KEY(target, record)
    ) WITHOUT ROWID, STRICT;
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

#[derive(Debug, Clone, Default, Eq, Hash, PartialEq)]
pub struct SearchFilters {
    pub path: Option<String>,
    pub authority: Option<String>,
    pub target: Option<String>,
    pub status: Option<String>,
    pub since: Option<String>,
}

pub type SearchKey = (String, u8, Corpus, SearchFilters);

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
    #[serde(skip_serializing_if = "Option::is_none")]
    authority: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    targets: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct SourceExcerpt {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub total_lines: u32,
    pub text: String,
    pub truncated: bool,
    pub url: Option<String>,
}

pub enum ReadLookup {
    Found(SourceExcerpt),
    Missing,
    Range,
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
        let (_, limit, corpus, ref filters) = key;
        if let Some(result) = self.cached(&key) {
            return Ok(result);
        }
        let filtered = *filters != SearchFilters::default();
        let precomputed = match (corpus, filtered) {
            (Corpus::Docs, false) => self.rank.top(&key.0, limit, deadline),
            _ => None,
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
                          AND (?3 IS NULL OR memory.path = ?3 OR instr(memory.path, ?3 || '/') = 1)
                          AND (?4 IS NULL OR (
                               SELECT status FROM memory_metadata WHERE record = memory.rowid
                              ) = ?4 COLLATE NOCASE)
                          AND (?5 IS NULL OR EXISTS (
                               SELECT 1 FROM memory_target WHERE record = memory.rowid AND target = ?5
                              ))
                          AND (?6 IS NULL OR (
                               SELECT date FROM memory_metadata WHERE record = memory.rowid
                              ) >= ?6)
                        ORDER BY score, rowid LIMIT ?2
                     )
                     SELECT memory.title, memory.path,
                            substr(snippet(memory, 2, '', '', '…', 20), 1, 320), memory.line,
                            memory_metadata.status, memory_metadata.date, memory_metadata.targets
                     FROM best CROSS JOIN memory
                     LEFT JOIN memory_metadata ON memory_metadata.record = memory.rowid
                     WHERE memory.rowid = best.rowid AND memory MATCH ?1
                     ORDER BY best.score, best.rowid",
                    rusqlite::types::Value::Integer(i64::from(limit)),
                    None,
                ),
                (Corpus::Docs, _) if filtered => (
                    "WITH best(rowid, score) AS MATERIALIZED (
                        SELECT docs.rowid, bm25(docs, 5.0, 3.0, 1.0) AS score
                        FROM docs JOIN source ON source.docs_id = docs.rowid
                        WHERE docs MATCH ?1
                          AND (?3 IS NULL OR source.path = ?3 OR instr(source.path, ?3 || '/') = 1)
                          AND (?4 IS NULL OR source.authority = ?4)
                        ORDER BY score, docs.rowid LIMIT ?2
                     )
                     SELECT docs.title, docs.path, substr(snippet(docs, 2, '', '', '…', 20), 1, 320),
                            source.authority
                     FROM best CROSS JOIN docs JOIN source ON source.docs_id = docs.rowid
                     WHERE docs.rowid = best.rowid AND docs MATCH ?1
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
                     SELECT docs.title, docs.path, substr(snippet(docs, 2, '', '', '…', 20), 1, 320),
                            source.authority
                     FROM best CROSS JOIN docs JOIN source ON source.docs_id = docs.rowid
                     WHERE docs.rowid = best.rowid AND docs MATCH ?1
                     ORDER BY best.score, best.rowid",
                    rusqlite::types::Value::Text(serde_json::to_string(&candidates.rowids)?),
                    Some(limit),
                ),
                (Corpus::Docs, Some(candidates)) => (
                    "WITH best(rowid, seq) AS (SELECT value, CAST(key AS INTEGER) FROM json_each(?2))
                     SELECT docs.title, docs.path, substr(snippet(docs, 2, '', '', '…', 20), 1, 320),
                            source.authority
                     FROM best CROSS JOIN docs JOIN source ON source.docs_id = docs.rowid
                     WHERE docs.rowid = best.rowid AND docs MATCH ?1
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
                     SELECT docs.title, docs.path, substr(snippet(docs, 2, '', '', '…', 20), 1, 320),
                            source.authority
                     FROM best CROSS JOIN docs JOIN source ON source.docs_id = docs.rowid
                     WHERE docs.rowid = best.rowid AND docs MATCH ?1
                     ORDER BY best.score, best.rowid",
                    rusqlite::types::Value::Integer(i64::from(limit)),
                    None,
                ),
            };
            let mut statement = reader.prepare_cached(sql)?;
            let decode = |row: &rusqlite::Row<'_>| {
                let mut document = Document {
                    title: row.get(0)?,
                    path: row.get(1)?,
                    snippet: row.get(2)?,
                    url: None,
                    line: None,
                    authority: None,
                    status: None,
                    date: None,
                    targets: None,
                };
                match corpus {
                    Corpus::Docs => document.authority = row.get(3)?,
                    Corpus::Memory => {
                        document.line = row.get(3)?;
                        document.status = row.get(4)?;
                        document.date = row.get(5)?;
                        document.targets = row
                            .get::<_, Option<String>>(6)?
                            .as_deref()
                            .map(serde_json::from_str)
                            .transpose()
                            .map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    6,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })?;
                    }
                }
                Ok(document)
            };
            let rows = match (corpus, filtered, final_limit) {
                (Corpus::Memory, _, _) => statement.query_map(
                    params![
                        key.0,
                        selector,
                        filters.path,
                        filters.status,
                        filters.target,
                        filters.since
                    ],
                    decode,
                )?,
                (Corpus::Docs, true, _) => statement.query_map(
                    params![key.0, selector, filters.path, filters.authority],
                    decode,
                )?,
                (Corpus::Docs, false, Some(limit)) => {
                    statement.query_map(params![key.0, selector, limit], decode)?
                }
                (Corpus::Docs, false, None) => {
                    statement.query_map(params![key.0, selector], decode)?
                }
            };
            let mut documents = rows.collect::<rusqlite::Result<Vec<_>>>()?;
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

    pub fn read_document(
        &self,
        path: &str,
        start_line: u32,
        end_line: u32,
        web: Option<&Url>,
    ) -> Result<ReadLookup> {
        const MAX_EXCERPT_BYTES: usize = 16 * 1024;
        if !safe_path(path) {
            return Ok(ReadLookup::Missing);
        }
        if start_line == 0 || end_line < start_line {
            return Ok(ReadLookup::Range);
        }
        let body: Option<String> = self
            .search_reader()?
            .prepare_cached(
                "SELECT coalesce(docs.body, memory.body)
                 FROM source
                 LEFT JOIN docs ON docs.rowid = source.docs_id
                 LEFT JOIN memory ON memory.rowid = source.memory_id
                 WHERE source.path = ?",
            )?
            .query_row([path], |row| row.get(0))
            .optional()?;
        let Some(body) = body else {
            return Ok(ReadLookup::Missing);
        };
        let mut text = String::new();
        let mut shown_end = start_line;
        let mut total_lines = 0;
        let mut truncated = false;
        for line in body.split_inclusive('\n') {
            total_lines += 1;
            if total_lines < start_line || total_lines > end_line || truncated {
                continue;
            }
            let mut take = (MAX_EXCERPT_BYTES - text.len()).min(line.len());
            while !line.is_char_boundary(take) {
                take -= 1;
            }
            if take > 0 {
                text.push_str(&line[..take]);
                shown_end = total_lines;
            }
            truncated = take < line.len();
        }
        if total_lines < start_line {
            return Ok(ReadLookup::Range);
        }
        let mut url = link(web, &self.revision, path)?;
        if let Some(url) = &mut url {
            use std::fmt::Write as _;
            write!(url, "#L{start_line}")?;
            if shown_end > start_line {
                write!(url, "-L{shown_end}")?;
            }
        }
        Ok(ReadLookup::Found(SourceExcerpt {
            path: path.to_owned(),
            start_line,
            end_line: shown_end,
            total_lines,
            text,
            truncated: truncated || end_line > total_lines,
            url,
        }))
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

pub fn valid_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || ![&bytes[..4], &bytes[5..7], &bytes[8..]]
            .into_iter()
            .flatten()
            .all(u8::is_ascii_digit)
    {
        return false;
    }
    let [Ok(year), Ok(month), Ok(day)] = [
        date[..4].parse::<u16>(),
        date[5..7].parse(),
        date[8..].parse(),
    ] else {
        return false;
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(400) || year.is_multiple_of(4) && !year.is_multiple_of(100) => 29,
        2 => 28,
        _ => 0,
    };
    year > 0 && (1..=days).contains(&day)
}

pub fn deadline(timeout_ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(timeout_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(path: &Path, include: &Include, files: &[(&str, &str)]) -> Result<Snapshot> {
        let mut archive = tar::Builder::new(Vec::new());
        for (path, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(body.len() as u64);
            header.set_cksum();
            archive.append_data(&mut header, path, body.as_bytes())?;
        }
        let archive = archive.into_inner()?;
        let mut builder = Builder::new(path)?;
        builder.populate(
            &mut archive.as_slice(),
            false,
            include,
            "fixture",
            "revision",
            1,
        )?;
        builder.publish(path, "fixture", &Sqlite::default(), None)
    }

    fn matches(
        snapshot: &Snapshot,
        corpus: Corpus,
        filters: SearchFilters,
    ) -> Result<serde_json::Value> {
        let search = ("\"quartz\"".into(), 1, corpus, filters);
        Ok(serde_json::from_str(
            snapshot.search(search, None, deadline(500))?.get(),
        )?)
    }

    #[test]
    fn indexed_knowledge_filters_run_before_the_limit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let include = Include {
            documents: vec!["guides".into()],
            document_metadata: Some("inventory.json".into()),
            max_file_bytes: 128,
            ..Include::default()
        };
        let snapshot = fixture(
            &temp.path().join("index.sqlite3"),
            &include,
            &[
                ("guides/topic/old.md", "# Quartz quartz quartz\n"),
                ("guides/topics/near.md", "# Quartz quartz\n"),
                ("guides/topic/new.md", "# Notes\nA quartz reference.\n"),
                ("guides/plain.md", "# Notes\nQuartz."),
                (
                    "inventory.json",
                    r#"{"documents":[
                    {"path":"guides/topic/old.md","authority":"historical evidence"},
                    {"path":"guides/topics/near.md","authority":"canonical"},
                    {"path":"guides/topic/new.md","authority":"canonical guidance"},
                    {"path":"guides/plain.md","authority":"unrecognized"}
                ]}"#,
                ),
            ],
        )?;
        let default = matches(&snapshot, Corpus::Docs, SearchFilters::default())?;
        assert_eq!(default[0]["path"], "guides/topic/old.md");
        assert_eq!(default[0]["authority"], "historical");
        let filtered = matches(
            &snapshot,
            Corpus::Docs,
            SearchFilters {
                path: Some("guides/topic".into()),
                authority: Some("current".into()),
                ..SearchFilters::default()
            },
        )?;
        assert_eq!(filtered[0]["path"], "guides/topic/new.md");
        assert_eq!(filtered[0]["authority"], "current");
        let unclassified = matches(
            &snapshot,
            Corpus::Docs,
            SearchFilters {
                path: Some("guides/plain.md".into()),
                authority: Some("unclassified".into()),
                ..SearchFilters::default()
            },
        )?;
        assert_eq!(unclassified[0]["path"], "guides/plain.md");
        Ok(())
    }

    #[test]
    fn indexed_memory_filters_use_structured_fields() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let include = Include {
            documents: vec![],
            memory: vec!["memory".into()],
            ..Include::default()
        };
        let snapshot = fixture(
            &temp.path().join("index.sqlite3"),
            &include,
            &[
                (
                    "memory/log.jsonl",
                    concat!(
                        "{\"title\":\"Quartz quartz quartz\",\"status\":\"draft\",\"date\":\"2025-02-01\",\"target\":\"station-a\"}\n",
                        "{\"title\":\"Quartz quartz\",\"status\":\"accepted\",\"date\":\"2024-02-28\",\"target\":\"station-a\"}\n",
                        "{\"title\":\"Quartz notes\",\"status\":\"Accepted\",\"created_at\":\"2024-02-29T10:00:00Z\",\"scope\":{\"target\":{\"id\":\"station-a\"},\"targets\":[\"station-b\"]}}\n",
                        "{\"title\":\"Quartz quartz quartz quartz\",\"status\":\"accepted\",\"date\":\"2025-02-01\",\"summary\":\"station-a\"}\n"
                    ),
                ),
                ("memory/plain.txt", "Quartz notes for station-a."),
            ],
        )?;
        for target in ["STATION-A", "station-b"] {
            let filtered = matches(
                &snapshot,
                Corpus::Memory,
                SearchFilters {
                    path: Some("memory".into()),
                    status: Some("accepted".into()),
                    target: Some(target.into()),
                    since: Some("2024-02-29".into()),
                    ..SearchFilters::default()
                },
            )?;
            assert_eq!(filtered[0]["path"], "memory/log.jsonl");
            assert_eq!(filtered[0]["line"], 3);
            assert_eq!(filtered[0]["status"], "Accepted");
            assert_eq!(filtered[0]["date"], "2024-02-29");
            assert_eq!(
                filtered[0]["targets"],
                serde_json::json!(["station-a", "station-b"])
            );
        }
        assert!(valid_date("2000-02-29"));
        assert!(!valid_date("1900-02-29"));
        assert!(!valid_date("2024-02-30"));
        assert!(!valid_date("2024-０-1"));
        Ok(())
    }

    #[test]
    fn excerpts_are_exact_and_limited_to_indexed_text() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let include = Include {
            documents: vec!["docs".into()],
            memory: vec!["memory".into()],
            systems: Some("catalog".into()),
            document_metadata: Some("inventory.json".into()),
            ..Include::default()
        };
        let oversized_line = "界".repeat(10_000);
        let snapshot = fixture(
            &temp.path().join("index.sqlite3"),
            &include,
            &[
                ("docs/a guide.md", "first\r\nsecond\r\nthird"),
                ("docs/long.md", &oversized_line),
                ("memory/plain.txt", "plain notes\n"),
                ("memory/raw.jsonl", "{\"summary\":\"raw record\"}\n"),
                ("catalog/system.yaml", "metadata: {id: sample}"),
                ("inventory.json", r#"{"documents":[]}"#),
                ("excluded.md", "hidden text"),
            ],
        )?;
        let web = Url::parse("https://example.com/fixture")?;
        let ReadLookup::Found(passage) =
            snapshot.read_document("docs/a guide.md", 2, 4, Some(&web))?
        else {
            anyhow::bail!("expected indexed source passage");
        };
        assert_eq!(passage.text, "second\r\nthird");
        assert_eq!(passage.start_line, 2);
        assert_eq!(passage.end_line, 3);
        assert_eq!(passage.total_lines, 3);
        assert!(passage.truncated);
        assert_eq!(
            passage.url.as_deref(),
            Some("https://example.com/fixture/src/commit/revision/docs/a%20guide.md#L2-L3")
        );
        let ReadLookup::Found(passage) = snapshot.read_document("docs/long.md", 1, 1, None)? else {
            anyhow::bail!("expected bounded source passage");
        };
        assert!(passage.truncated);
        assert_eq!(passage.text.len(), 16_383);
        assert_eq!(passage.text, oversized_line[..16_383]);
        let ReadLookup::Found(passage) = snapshot.read_document("memory/plain.txt", 1, 1, None)?
        else {
            anyhow::bail!("expected plain text memory");
        };
        assert_eq!(passage.text, "plain notes\n");
        assert!(!passage.truncated);
        assert!(matches!(
            snapshot.read_document("memory/plain.txt", 2, 2, None)?,
            ReadLookup::Range
        ));
        for excluded in [
            "memory/raw.jsonl",
            "catalog/system.yaml",
            "inventory.json",
            "excluded.md",
            "docs",
            "../excluded.md",
        ] {
            assert!(
                matches!(
                    snapshot.read_document(excluded, 1, 1, None)?,
                    ReadLookup::Missing
                ),
                "{excluded}"
            );
        }
        Ok(())
    }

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
        let old = ("old".to_owned(), 5, Corpus::Docs, SearchFilters::default());
        let fresh = (
            "fresh".to_owned(),
            5,
            Corpus::Docs,
            SearchFilters::default(),
        );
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
