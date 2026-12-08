# Gitea Brain Query

Give agents fast, authenticated search over a Git repository. The Rust service indexes one branch in SQLite and returns short results linked to the exact commit.

## Benchmark results

| Per workflow | Direct Gitea API | Separate Rust CLI calls | Rust batch |
| --- | ---: | ---: | ---: |
| p95 latency | 125.45 ms | 16.22 ms | **5.58 ms** |
| Mean client CPU time | 50.96 ms | 12.53 ms | **4.28 ms** |
| Peak client RSS | 23.21 MiB | 7.84 MiB | **7.80 MiB** |
| HTTP requests | 5 | 3 | **1** |
| Mean client output tokens | 148 | 660 | 605 |

160 runs per mode on the live Gitea host using real data at the same commit. Direct requests used HTTPS and averaged **35,496 raw response tokens**. The direct client extracted 148 output tokens using paths, a line number and excerpts supplied in advance. The Rust service ran on loopback and searched for the evidence. [Full results and methodology](benchmarks/RESULTS.md)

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
./target/release/gitea-brain-query query docs "database recovery" --limit 5
./target/release/gitea-brain-query query memory "deployment rollback" --limit 5
./target/release/gitea-brain-query query status
```

Use `query read` to open lines at a search result's commit and `query batch --stdin` to combine searches and lookups. Write through Git and use `query wait --revision SHA --timeout 20s` to wait for the accepted commit to become searchable.

## Development

Run `cargo test --locked` for unit tests. The development guide covers CI checks and release-binary testing. [Development guide](docs/development.md)

[Configuration and HTTP API](docs/configuration.md) · [MIT license](LICENSE)
