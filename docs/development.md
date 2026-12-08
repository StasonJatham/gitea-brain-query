# Development

Install Rust 1.89 or newer with rustfmt and Clippy, a C toolchain for bundled SQLite, Git, and Python 3.12 or newer for the workflow checks.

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

GitHub CI runs these checks on Linux and scans for dependency advisories and secrets.

[Benchmark commands](../benchmarks/README.md) · [Security reporting](../.github/SECURITY.md)
