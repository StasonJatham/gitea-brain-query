# Benchmark harness

See [benchmark results](RESULTS.md) for the published measurements. Run the commands below from the repository root with Python 3.12 or newer and an existing writable scratch directory.

```sh
cargo build --release --locked
```

## Live Gitea API comparison

Run the query service against the same Gitea branch as the direct client. Install PyYAML and tiktoken, and make the external `time` command available on `PATH`. Supply `BENCHMARK_GITEA_TOKEN` and `BRAIN_QUERY_TOKEN` through your secret store.

Create a private JSON file with one or more workflows. Match each document and memory query to its expected first search hit. The direct client uses the known paths and line numbers to retrieve equivalent evidence at the same commit.

```json
[
  {
    "docs": {"query": "database recovery", "path": "docs/recovery.md", "title": "Database recovery", "excerpt": "Database recovery"},
    "memory": {"query": "restore verification", "path": "memory/facts.jsonl", "line": 1, "field": "summary", "excerpt": "restore verification"},
    "target": {"id": "database", "path": "catalog/systems/database.yaml", "name": "Database", "status": "active", "access_path": "catalog/access/database.yaml", "access_method": "ssh"}
  }
]
```

```sh
python3 benchmarks/evidence_workflow.py \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage --scenario-file /path/to/workflows.json \
  --gitea-url https://gitea.example.org --gitea-repository team/knowledge \
  --query-url https://query.example.org --gitea-branch main \
  --samples 160 --rss-samples 24 --tokenizer o200k_base
```

Pass `--gitea-pid` and `--query-pid` to measure the corresponding processes when they are local. Reports contain aggregate timing, resource, and token counts. Keep your scenario file and credentials private.

## Synthetic benchmarks and verification

```sh
python3 benchmarks/benchmark.py \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage --requests 600
```

This creates a disposable bare Git repository, a mock authenticated Gitea API and a loopback service. It reports latency, throughput, refresh time, archive traffic, index size and RSS. Use `--requests 0` for functional checks only, or pass `--settings` with additional TOML to compare configurations.

## Git-to-query workflow

```sh
python3 benchmarks/agent_workflow.py \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage --p95-budget-ms 1000
```

This fixture checks branch isolation, post-merge visibility, record provenance and recovery from a malformed memory update. It reports indexing delay separately from query latency.

## Compare two builds

For the public-corpus runs, use bare checkouts of the [Rust Book](https://github.com/rust-lang/book) at `c976903459e37407cfa6964530ea3469957b3549` and the [Kubernetes website](https://github.com/kubernetes/website) at `91e8a7cbcdccfc9139b4fcd967b16710e3fb7f50`. Pin each checkout's `main` ref and fetch the selected document blobs before running in direct Git mode.

```sh
python3 benchmarks/audit_benchmark.py \
  --baseline /path/to/before \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage \
  --book /path/to/book.git --kubernetes /path/to/kubernetes-website.git
```

Add `--profile` on macOS to collect a CPU sample and heap snapshot. Use `--tuning mmap_mib=64` to repeat the run with memory mapping. For separate macOS allocation measurements:

```sh
python3 benchmarks/audit_allocations.py \
  --baseline /path/to/before --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage --book /path/to/book.git
```

To compare broad-search concurrency and batched targets:

```sh
python3 benchmarks/compare.py \
  --before /path/to/old/binary --after target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage --groups 100
```

## Compare with the legacy client

Install PyYAML and supply the legacy module, repository and exact commit.

```sh
python3 benchmarks/compare_legacy.py \
  --binary target/release/gitea-brain-query \
  --legacy-client /path/to/bin/ops_brain.py \
  --legacy-repo /path/to/approved/ops-brain-checkout \
  --legacy-revision "$ACCEPTED_LEGACY_REVISION" \
  --scratch /path/to/disposable/storage --samples 40
```

## Source checks

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```
