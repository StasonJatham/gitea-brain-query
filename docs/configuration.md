# Configure Gitea Brain Query

Each instance indexes one repository branch. Copy [config.example.toml](../config.example.toml) to `config.toml` and choose one `[source]` block.

| Source | What to set |
| --- | --- |
| **Bare Git repository** | `kind = "git"`, `git_dir`, `branch`. Install Git on the service host. Add `web_url` for commit links. |
| **Gitea API** | `kind = "gitea"`, `url`, `owner`, `repo`, `branch`. For a private repo, set `token_env` to the name of an environment variable holding a read token. Match `archive_has_prefix` to Gitea's `PREFIX_ARCHIVE_FILES` setting. |

## Choose what to index

In `[include]`, set `documents` to the files or directories agents should be able to search. Add optional sources as needed.

- **Memory** uses `memory` for a separate search over text and JSON Lines files.
- **Catalog lookups** use `systems` for YAML or JSON with `metadata.id`. Optional `access` records link via `spec.target`.
- **Document authority** uses `document_metadata` for a JSON manifest such as `{"documents":[{"path":"docs/recovery.md","authority":"current"}]}`.

Give each instance its own writable SQLite `index` file and keep it private. The index contains the selected text.

## Start and query

Set `BRAIN_QUERY_TOKEN` from your secret store in both the server and client environments. For remote clients, serve HTTPS through `[tls]` or a reverse proxy and set `BRAIN_QUERY_URL` on the client.

```sh
./target/release/gitea-brain-query serve config.toml
# In another terminal
./target/release/gitea-brain-query query docs "database recovery" --limit 3
```

| To | Run after `gitea-brain-query query` |
| --- | --- |
| Find previous incidents | `memory "restore" --target database --since 2026-01-01` |
| Open lines at the commit returned by search | `read docs/recovery.md --at SHA --lines 10:30` |
| Check the indexed commit | `status` |
| Wait for a pushed commit to become searchable | `wait --revision SHA --timeout 20s` |

Replace `SHA` with a full commit hash. For `revision_mismatch`, search again to get the active revision. Use `--help` on each command for filters and limits. Git still handles writes.

Put `--compact` before a command to omit repeated source URLs and null fields from its JSON output. The revision, paths, lines, and result data are retained. Add `--snippet-chars N` after `--compact` to shorten search excerpts when context is limited. Pin an exact `read` when you need more text.

`refresh_seconds` controls how often the service checks for changes. Set `max_stale_seconds = 0` to refuse queries when the current upstream commit cannot be verified.

<details>
<summary>HTTP API and mixed batches</summary>

Send `Authorization: Bearer <query token>` to `/v1/` endpoints.

| Endpoint | JSON body |
| --- | --- |
| `POST /v1/docs` | `query`, optional `limit`, `path`, `authority` |
| `POST /v1/memory` | `query`, optional `limit`, `path`, `target`, `status`, `since` |
| `POST /v1/target`, `POST /v1/targets` | `query` for one ID, `queries` for an array |
| `POST /v1/read` | `path`, `revision`, `start_line`, `end_line` for indexed text |
| `POST /v1/batch` | `requests` array with up to 16 operations on one snapshot |
| `GET /v1/status`, `GET /livez`, `GET /readyz` | No body. The last two endpoints are unauthenticated. |

Send the same batch JSON to `query batch --stdin`.

```json
{"requests":[{"op":"target","query":"database"},{"op":"docs","query":"database recovery","limit":2}]}
```

</details>
