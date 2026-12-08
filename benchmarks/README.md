# Benchmark harness

See [benchmark results](RESULTS.md) for the published measurements. Run the commands below from the repository root with Python 3.12 or newer and an existing writable scratch directory.

```sh
cargo build --release --locked
```

## Matched pinned-read comparison

Run the query service against the same revision as Gitea. Set `BENCHMARK_GITEA_TOKEN` and `BRAIN_QUERY_TOKEN` from your secret store. Install tiktoken and put the external `time` command on `PATH`.

Create a private JSON file with paths and line ranges from your repository. Use a range of document sizes.

```json
[{"path":"docs/recovery.md","start_line":2,"end_line":12}]
```

```sh
python3 benchmarks/pinned_read.py \
  --binary target/release/gitea-brain-query --scratch /path/to/disposable/storage \
  --scenario-file /path/to/reads.json --revision "$REVISION" \
  --gitea-url https://gitea.example.org --gitea-repository team/knowledge \
  --query-url https://query.example.org --samples 120 --rss-samples 24
```

The harness checks that both clients emit identical excerpts and provenance. It counts the raw Gitea response separately from the extracted client output.

## Search workflow with known source paths

Run the query service against the same Gitea branch as the direct client. Install PyYAML and tiktoken, and make the external `time` command available on `PATH`. Supply `BENCHMARK_GITEA_TOKEN` and `BRAIN_QUERY_TOKEN` through your secret store.

Create a private JSON file with one or more workflows. Match each document and memory query to its expected first search hit. The direct client needs paths, lines, and excerpts in advance. Use this harness to verify the evidence and measure the two workflows separately.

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

The Git-to-query integration check also reports indexing delay and CLI latency. [Development checks](../docs/development.md#run-the-checks)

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
