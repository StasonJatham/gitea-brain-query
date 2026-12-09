mod build;
mod memory;
mod rank;

use std::{
    collections::HashMap,
    num::NonZeroUsize,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use lru::LruCache;
use reqwest::Url;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};

use crate::config::{Sqlite, extend_url, safe_path};

pub use build::{Builder, clean_staging, lock_index};
use rank::TermScores;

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

pub(crate) const MAX_FULL_READ_BYTES: usize = 256 * 1024;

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
        let Some(body) = self.document_body(path)? else {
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

    pub(crate) fn document_body(&self, path: &str) -> Result<Option<String>> {
        if !safe_path(path) {
            return Ok(None);
        }
        let body = self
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
        Ok(body)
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
mod tests;
