# Configuration and HTTP API

Use [config.example.toml](../config.example.toml) as the starting configuration. One process serves one repository.

## Choose a source

- **Direct Git.** Set `source.kind = "git"` and `git_dir` to a bare repository. On a Gitea host, find it under the configured `[repository] ROOT`. Give the service read access to that repository and install Git on the service host. Set `web_url` to the repository URL to include commit links. [Gitea repository settings](https://docs.gitea.com/1.26/administration/config-cheat-sheet/#repository-repository)
- **Gitea API.** Set `source.kind = "gitea"`, instance URL, owner, repository and branch. Use a scoped read token for a private repo. Set `archive_has_prefix` to match Gitea's `PREFIX_ARCHIVE_FILES` setting. The service downloads an archive when the branch revision changes. [Gitea API](https://docs.gitea.com/api/1.26/)

Give each service instance its own SQLite file on private, writable local storage. The index contains the selected repository text. Grant the query token only to clients allowed to read that indexed content.

## Choose what to index

- **Documents.** Include selected files or directories under `include.documents`. Supported formats are Markdown, plain text, reStructuredText and AsciiDoc. Files above `max_file_bytes` are skipped.
- **Document authority.** Set `include.document_metadata` to an optional JSON manifest such as `{"documents":[{"path":"docs/recovery.md","authority":"current"}]}`. Supported labels are `current`, `historical`, `retired`, `reference` and `unclassified`. `canonical` maps to `current`. Missing or unrecognized labels are `unclassified`. The manifest has its own `max_document_metadata_bytes` limit, 2 MiB by default.
- **Memory.** Add paths under `include.memory` for a separate search corpus. In addition to document formats, memory accepts JSON Lines files such as `.jsonl` and `.ndjson`. Each record is indexed with its source line and selected fields such as `summary`, `symptom` and `resolution`. The file-size limit applies to each record. A malformed record fails the refresh and preserves the previous snapshot.
- **Catalog.** Set `include.systems` and optionally `include.access` for exact and batch target lookups. A YAML or JSON system has `metadata.id` and can supply `metadata.name`, `metadata.status`, `spec.type`, `spec.cluster`, `spec.namespace`, `spec.aliases`, and `status.last_verified`. An access record requires `spec.target` and can supply `spec.method`.

## Connect an agent

The service listens on loopback by default. To expose it over HTTPS, configure `[tls]` with a PEM certificate and private key or use a TLS reverse proxy. Set `BRAIN_QUERY_URL` and supply `BRAIN_QUERY_TOKEN` through the agent's secret store. The client prints JSON on stdout and exits nonzero on errors. Set `BRAIN_QUERY_TIMEOUT_MS` to override the 900 ms default.

Use `query docs TEXT` and `query memory TEXT` for search, `query target ID` and `query targets ID ...` for catalog records, and `query status` for the indexed revision. Give agents separate Git write access when they need to update the repository.

| CLI command | Options |
| --- | --- |
| `query docs TEXT` | `--path PATH` for a file or directory, `--authority LABEL`, `--limit N`. |
| `query memory TEXT` | `--path PATH`, `--target ID`, `--status STATUS`, `--since YYYY-MM-DD`, `--limit N`. The date filter is inclusive. |
| `query read PATH --at REV --lines 10:30` | Use the full revision from a search result. Line numbers start at 1 and both endpoints are included. |
| `query batch --stdin` | Reads the mixed-batch request below as JSON. |
| `query wait --revision REV --timeout 20s` | Polls until the exact upstream revision is ready and searchable. Timeout supports `ms` and `s` up to 300 seconds. |

CLI errors use JSON on stderr with `error`, `message` and, for HTTP errors, `http_status`. Each command supports `--help`. Use `--version` to check the installed binary.

## HTTP API

Send the bearer token with the `/v1/` requests.

| Endpoint | Request and result |
| --- | --- |
| `POST /v1/docs` | `{"query":"database recovery","limit":5}`. Optional `path` and `authority` filters. |
| `POST /v1/memory` | Same `query`, `limit` and `path` fields. Optional `target`, `status` and `since` filters. JSON Lines hits include line numbers and available structured metadata. |
| `POST /v1/target` | `{"query":"system-id"}`. Exact ID or unique alias. An ambiguous alias returns HTTP 409. |
| `POST /v1/targets` | `{"queries":["system-1","system-2"]}`. Up to 100 lookups from one revision. Results follow input order. |
| `POST /v1/read` | `path`, full `revision`, `start_line` and `end_line`. Returns up to 100 lines and 16 KiB of indexed text per request. |
| `POST /v1/batch` | Up to 16 operations per request and a 32 KiB request body. Each operation uses the same snapshot. |
| `GET /v1/status` | Indexed and upstream revisions, refresh status, timestamps and supported features. |
| `GET /livez`, `GET /readyz` | Process and index checks available without a token. |

Read access is limited to indexed documents and plain-text memory. For JSON Lines memory, use the memory result's excerpt and commit-pinned line link. If the requested revision differs from the active snapshot, `read` returns `revision_mismatch` (HTTP 409). Run the search again to get the current revision.

Mixed batches return a top-level `revision` and `stale` flag. Each item contains `op` and `result`, or `op`, `error` and `http_status`. Results follow input order.

```json
{
  "requests": [
    {"op": "target", "query": "database"},
    {"op": "docs", "query": "database recovery", "limit": 2},
    {"op": "memory", "query": "restore", "target": "database"}
  ]
}
```

## Freshness and tuning

Searches return the indexed commit and a `stale` flag. Document and memory searches return five results by default and accept a limit of 1–20. A background worker builds and publishes the index atomically, so searches can finish against a complete snapshot while the next revision is indexed.

Set `max_stale_seconds = 0` to require a verified snapshot for the current upstream commit. A missing or expired usable snapshot returns HTTP 503. Tune refresh cadence, search readers, page cache, mmap, request capacity and archive limits in the example config. Set `sqlite.search_cache_entries = 0` to disable response caching and `sqlite.rank_cache_mib = 0` to use native SQLite ranking for all searches.
