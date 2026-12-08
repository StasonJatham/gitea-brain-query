# Gitea Brain Query

A read-only Rust service for searching a repository used as shared knowledge by agents. It indexes an approved branch into SQLite and returns short, revision-pinned answers over HTTP. One process serves one repository.

## Run

Build with Rust 1.89 or newer and a C toolchain for the bundled SQLite library.

```sh
cargo build --release --locked
cp config.example.toml config.toml
# Set the source, paths to index, and location of the SQLite file.
# Supply BRAIN_QUERY_TOKEN from your service's secret store.
./target/release/gitea-brain-query serve config.toml
```

- **Direct Git.** Set `source.kind = "git"` and point `git_dir` at a bare repository. On a Gitea host, find it under the configured `[repository] ROOT` and give the service read access to that repository only. This mode needs `git` and can use a read-only mount of the repository. It reads the branch ref and streams only configured Git paths. [Gitea repository settings](https://docs.gitea.com/1.26/administration/config-cheat-sheet/#repository-repository)
- **Gitea API.** Set `source.kind = "gitea"`, instance URL, owner, repository and branch. Supply a repository-scoped read token in the configured environment variable for a private repo. This mode checks the branch API and downloads the commit archive only when the revision changes. Set `archive_has_prefix` to match Gitea's `PREFIX_ARCHIVE_FILES` setting. [Gitea API](https://docs.gitea.com/api/1.26/)
- Run the index on a private, local, writable filesystem. Give each service instance its own SQLite file. The SQLite file contains the selected repository text. Use a private service account and a TLS reverse proxy for remote access. The query token grants access to the indexed data and is independent of Gitea's per-user permissions.

Select Markdown, plain text, reStructuredText or AsciiDoc paths under `include.documents`. Matching files above `max_file_bytes` are skipped. The optional GitBrain-style catalog supports YAML and JSON. System records require `metadata.id` and can supply `metadata.name`, `metadata.status`, `spec.type`, `spec.cluster`, `spec.namespace`, `spec.aliases`, and `status.last_verified`. Access records require `spec.target` and can supply `spec.method`. Target responses include selected fields and source links. For a general knowledge repository, the document paths alone are enough.

## Query from an agent

Use the same Rust binary as an HTTPS client. Set the service URL and supply
`BRAIN_QUERY_TOKEN` through your agent's secret store.

```sh
export BRAIN_QUERY_URL=https://query.example.org
gitea-brain-query query docs "database recovery" --limit 5
gitea-brain-query query memory "deployment rollback" --limit 5
gitea-brain-query query target example-system
gitea-brain-query query targets example-system second-system
gitea-brain-query query status
```

The client prints JSON on stdout and exits nonzero on HTTP or transport errors.
Its default request timeout is 900 ms. Override it with
`BRAIN_QUERY_TIMEOUT_MS` when needed. The service defaults to listening on
loopback. Set `[tls]` with a PEM certificate and private key to bind on a network
interface, or place the loopback service behind a TLS reverse proxy.

Set `include.memory` to selected paths or directories for the separate memory
corpus. It accepts the same text formats as documents and JSON Lines files
(`.jsonl` or `.ndjson`). Each JSON Lines record is indexed separately with its
one-based line number. The service searches selected text fields such as
`title`, `id`, `summary`, `text`, `content`, `scope`, `symptom`,
`root_cause` and `resolution`. Unrecognized fields are ignored. The file-size
limit is applied per JSON Lines record, so a ledger can exceed that limit. A
malformed record fails the refresh and preserves the previous snapshot.
Only include files whose indexed contents may be read by holders of the query token.

| Endpoint | Result |
| --- | --- |
| `POST /v1/docs` | Ranked excerpts with paths and commit links. The default limit is 5, up to 20. |
| `POST /v1/memory` | Ranked memory excerpts. JSON Lines results include a source line and a commit-pinned link. |
| `POST /v1/target` | Exact system ID or a unique normalized alias. Send `{"query":"system-id"}`. An ambiguous alias returns HTTP 409. |
| `POST /v1/targets` | Up to 100 target lookups from one revision. Send `{"queries":["system-1","system-2"]}`. Results and per-item errors follow input order. |
| `GET /v1/status` | Indexed and upstream revisions, refresh status and UTC Unix timestamps. |
| `GET /livez`, `GET /readyz` | Unauthenticated process and index readiness checks. |

Every successful query includes the indexed commit and a `stale` flag. An unavailable source or invalid refresh leaves the previous complete snapshot searchable for up to `max_stale_seconds` since its last confirmation. Expired and missing snapshots return HTTP 503. Set `max_stale_seconds = 0` to require a verified snapshot for the current upstream commit.

## Write through Git

Give the agent its usual Git write credential for a writable checkout. The
agent edits files, commits them and pushes a branch for review. The query token
only grants read access to searches.

```sh
git switch -c agent/add-handoff
# Update docs/deploy.md and add a record to memory/handoff.jsonl.
git add docs/deploy.md memory/handoff.jsonl
git commit -m "docs: record deployment handoff"
git push -u origin HEAD
```

Include the relevant directories under `include.documents` and `include.memory`.
Once the change merges into the configured branch, use
`gitea-brain-query query status` to confirm that its indexed SHA is the merged
commit. Then search the new content with `query docs` or `query memory`. The time
for a new revision to appear depends on the refresh interval and indexing time.
Query latency is measured separately.

### Reproduce the agent workflow

After a release build, run the integration test with a writable scratch directory.
It creates a bare repo and synthetic knowledge, pushes a branch, verifies that
the branch content stays out of search, merges it into `main` and confirms that
both corpora return the new commit. No Gitea account or real credentials are
needed.

```sh
python3 scripts/agent_workflow.py \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage \
  --p95-budget-ms 1000
```

The test reports document and memory query latency separately from the time to
index the merged commit. It also checks that a malformed memory update preserves
the last good snapshot and that a valid follow-up restores freshness.

## Index and tuning

See [PERFORMANCE.md](PERFORMANCE.md) for the latest audit and reproducible measurements.

Exact lookups use compact SQLite primary-key tables for IDs, aliases and access paths. Document search uses FTS5 with BM25 ranking. SQLite ranks the top matches before generating excerpts. Concurrent requests for the same search and revision share one execution. Search readers use prepared statements and immutable snapshots, and exact lookups have a dedicated connection. Smaller SQLite page caches and disabled memory mapping are the defaults. Memory mapping remains configurable. The query path serves results from memory and local SQLite. [SQLite FTS5](https://www.sqlite.org/fts5.html) · [SQLite memory-mapped I/O](https://www.sqlite.org/mmap.html)

- **Hot.** A bounded in-memory cache holds small repeated searches. Idle entries expire after `sqlite.hot_cache_seconds`, and revision swaps discard the previous cache.
- **Warm.** SQLite retains the active revision on local disk. Recent verification is checkpointed as file metadata so a restart during an outage cannot restart the grace period. Expired snapshots and abandoned staging files are purged.
- **Cold.** Git retains commit history according to the repository's retention policy. The service keeps one published SQLite snapshot.

One background worker builds each new revision in a staging SQLite file, validates it and atomically replaces the published index. Requests already using the previous snapshot can finish against it. `config.example.toml` includes knobs for reader count, page cache, mmap, query cache, refresh interval, archive limits and request capacity. Set `sqlite.search_cache_entries = 0` to bypass cached responses. Set `sqlite.rank_cache_mib = 0` to use native SQLite ranking for every search.

## Verify and benchmark

```sh
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo build --release --locked
python3 scripts/benchmark.py \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage \
  --requests 600
```

The benchmark uses a disposable bare Git repository, a mock authenticated Gitea API and loopback HTTP. It reports p50/p95/p99, throughput, refresh time, archive traffic, index size and post-run RSS. It exercises private-token auth, unchanged revisions, failed refreshes, startup from a cached index, stale expiry and recovery, revision changes and document deletion. Set `--requests 0` for functional checks only, or pass `--settings` with additional TOML to compare configurations.

See [PERFORMANCE.md](PERFORMANCE.md) for measurements and reproduction steps.

## License

[MIT](LICENSE).
