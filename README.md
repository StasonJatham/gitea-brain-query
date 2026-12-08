# Gitea Brain Query

Give agents fast, authenticated search over a Git repository. The Rust service indexes one branch in SQLite and returns short results linked to the exact commit.

## Benchmark results

| Workload | p95 latency |
| --- | ---: |
| Broad document search, 4,600 documents | **7.42 ms** |
| Broad document search, 16,000 documents | **14.21 ms** |
| Document search from a fresh CLI process | **90.01 ms** |
| Memory search from a fresh CLI process | **89.91 ms** |

Measured on Apple M4 over loopback. The 4,600-document run reached **3,872 queries/s** with **16.25 MiB** peak sampled service memory. [Full results](benchmarks/RESULTS.md)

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

Write through normal Git commands. New content becomes searchable after it reaches the indexed branch and the next refresh completes.

[Configuration and HTTP API](docs/configuration.md) · [MIT license](LICENSE)
