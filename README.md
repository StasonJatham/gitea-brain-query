# Gitea Brain Query

Give your agent fast, authenticated access to runbooks, decisions, and memory stored in Git. Ask for what you need and get a short excerpt with its file, line range, and commit.

A Rust service indexes a branch in SQLite whenever it changes. Queries use that index, so agents can search and read evidence without cloning the repository or downloading full files. Batch related lookups into one request and keep writing through Git. Point the service at a Gitea API or a local bare repository.

## Benchmark results

120 pinned reads per client on a live Gitea host, using real repository data. Both clients printed identical JSON for the same file, commit, and lines.

| Per pinned read | Direct Gitea API + extraction | Rust CLI `--compact` |
| --- | ---: | ---: |
| p95 latency | 64.17 ms | **4.62 ms** |
| Mean client CPU | 38.96 ms | 2.28 ms |
| Peak client memory | 23.74 MiB | 8.43 MiB |
| Raw HTTP response tokens | 3,033 | 317 |
| Tokens returned to the agent | 250 | 250 |

The direct client used Gitea’s routed HTTPS endpoint. The Rust client used loopback HTTPS on the same host. [Methodology and compact search results](benchmarks/RESULTS.md)

## Quick start

Build with Rust 1.89 or newer and a C toolchain.

```sh
git clone https://github.com/StasonJatham/gitea-brain-query.git
cd gitea-brain-query
cargo build --release --locked
cp config.example.toml config.toml
```

Set `[source]` to your bare repository or use the Gitea API example in the config. Set `[include].documents` to the files and directories to search, then load a shared `BRAIN_QUERY_TOKEN` from your secret store. For a private Gitea API source, also supply `BRAIN_GITEA_TOKEN` as shown in the example.

```sh
./target/release/gitea-brain-query serve config.toml
```

In a second terminal, load the same query token and run:

```sh
./target/release/gitea-brain-query query status
./target/release/gitea-brain-query query --compact docs "database recovery" --limit 3
```

`status` shows when the first index is ready. For remote clients, set `BRAIN_QUERY_URL` to your HTTPS endpoint. [Configuration and HTTP API](docs/configuration.md)

## Query from an agent

Put the built binary on the agent’s `PATH` and give its tool environment the query URL and token. Copy the [agent skill](.agents/skills/gitea-brain-query/SKILL.md) with its containing folder to your agent’s skills directory. Codex loads it from `.agents/skills/gitea-brain-query/` in the workspace.

The skill teaches the agent to search first, open only the relevant lines at the indexed commit, and check when a Git write becomes searchable.

[Development](docs/development.md) · [MIT license](LICENSE)
