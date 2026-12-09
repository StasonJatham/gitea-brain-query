# Configuration

Start with [config.example.toml](../config.example.toml). Each service indexes one repository branch.

| Source | Required settings |
| --- | --- |
| Local bare Git | `kind = "git"`, `git_dir`, `branch`. Install Git on the service host. Add `web_url` for commit links. |
| Gitea API | `kind = "gitea"`, `url`, `owner`, `repo`, `branch`. Set `token_env` for a private repo and match `archive_has_prefix` to Gitea’s `PREFIX_ARCHIVE_FILES`. |

Set `[include].documents` to searchable paths. Enable `memory` for a separate search of text and JSON Lines files. For catalog lookups, set `systems` to records with `metadata.id` and optionally `access` to records linked by `spec.target`. To filter by document authority, set `document_metadata` to a JSON manifest with a `documents` array of `{path, authority}` records.

Use a separate writable SQLite `index` per service and restrict access to it. It contains the indexed text. Set the same query token in the server and client environments. For remote access, use `[tls]` or a reverse proxy in front of a loopback listener.

`refresh_seconds` controls upstream checks. Set `max_stale_seconds = 0` to refuse queries when the current upstream commit can’t be verified.

## HTTP API

Use `Authorization: Bearer <query token>` for `/v1/` routes. Health routes `GET /livez` and `GET /readyz` are unauthenticated.

| Endpoint | JSON body |
| --- | --- |
| `POST /v1/docs` | `query`, optional `limit`, `path`, `authority` |
| `POST /v1/memory` | `query`, optional `limit`, `path`, `target`, `status`, `since` |
| `POST /v1/target`, `POST /v1/targets` | `query` for one ID, `queries` for an array |
| `POST /v1/read` | `path`, `revision`, `start_line`, `end_line` |
| `POST /v1/read-full` | `path`, `revision`. Returns the indexed UTF-8 file as plain text, up to 256 KiB. |
| `POST /v1/batch` | `requests` array with up to 16 operations on one snapshot |
| `GET /v1/status` | No body |

See the [agent skill](../.agents/skills/gitea-brain-query/SKILL.md) for CLI examples and the batch request format.
