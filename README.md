# Gitea Brain Query

Give agents fast, authenticated search over a Git repository. The Rust service indexes one branch in SQLite and returns short results linked to the exact commit.

## Benchmark results

120 reads of real repository data per client. Both clients received the same file, commit, and line range and printed identical JSON.

| Per pinned read | Direct Gitea API + extraction | Rust CLI `--compact` |
| --- | ---: | ---: |
| Tokens returned to the agent | 250 | 250 |
| Raw HTTP response tokens | 3,033 | 317 |
| p95 latency | 64.17 ms | 4.62 ms |
| Mean client CPU | 38.96 ms | 2.28 ms |
| Peak client memory | 23.74 MiB | 8.43 MiB |

Gitea used its live HTTPS route. Rust used HTTPS on the same host over loopback. [Methodology](benchmarks/RESULTS.md)

## Quick start

Build with Rust 1.89 or newer and a C toolchain.

```sh
git clone https://github.com/StasonJatham/gitea-brain-query.git
cd gitea-brain-query
cargo build --release --locked
cp config.example.toml config.toml
```

Set `[source]` to a bare Git repository or your Gitea instance. Choose paths under `[include]` and add `memory = ["memory"]` for memory search. Export `BRAIN_QUERY_TOKEN` from your secret store, then start the service.

```sh
./target/release/gitea-brain-query serve config.toml
```

## Query from an agent

Use the same query token in the CLI environment. Set `BRAIN_QUERY_URL` to your HTTPS endpoint when connecting remotely.

```sh
./target/release/gitea-brain-query query --compact docs "database recovery" --limit 5
./target/release/gitea-brain-query query memory "deployment rollback" --limit 5
./target/release/gitea-brain-query query status
```

Use `query read` to open lines at a search result's commit and `query batch --stdin` to combine searches and lookups. Write through Git and use `query wait --revision SHA --timeout 20s` to wait for the accepted commit to become searchable.

## Development

Run `cargo test --locked` for unit tests. The development guide covers CI checks and release-binary testing. [Development guide](docs/development.md)

[Configuration and HTTP API](docs/configuration.md) · [MIT license](LICENSE)
