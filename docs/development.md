# Development

Install Rust 1.89 or newer with rustfmt and Clippy, a C toolchain for bundled SQLite, Git, and Python 3.12 or newer for the workflow checks.

| Path | Responsibility |
| --- | --- |
| `src/main.rs`, `src/cli.rs` | Command dispatch and the agent client |
| `src/server/` | Service startup, refresh scheduling, and authenticated HTTP routes |
| `src/index/` | SQLite schema, snapshot construction, search, and ranking |
| `src/config.rs`, `src/source.rs` | Configuration and access to Git or Gitea |
| `tests/`, `benchmarks/` | End-to-end checks and performance measurement |

## Run the checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
cargo package --locked
```

The workflow checks create disposable Git repositories and SQLite indexes and use loopback services. Run them after building the release binary.

```sh
scratch=$(mktemp -d)
python3 -B tests/agent_workflow.py --binary target/release/gitea-brain-query \
  --scratch "$scratch" --docs 30 --memory-records 30 --samples 3
python3 -B benchmarks/benchmark.py --binary target/release/gitea-brain-query \
  --scratch "$scratch" --docs 30 --excluded-mib 1 --requests 0
rmdir "$scratch"
```

Keep unit tests with their modules. Use the workflow checks for changes that affect the CLI, HTTP responses, or index refresh. Include `Cargo.lock` updates with dependency changes. GitHub CI runs these checks on Linux and scans for dependency advisories and secrets.

[Benchmark commands](../benchmarks/README.md) · [Security reporting](../.github/SECURITY.md)
