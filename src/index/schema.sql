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
