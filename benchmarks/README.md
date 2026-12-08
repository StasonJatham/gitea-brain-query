# Reproduce the benchmarks

Build with `cargo build --release --locked`. Run from the repository root with Python 3.12+ and a writable scratch directory. [Published results](RESULTS.md)

## Matched pinned-read comparison

Point both clients at the same indexed commit. Install tiktoken and put the external `time` on `PATH`. Supply `BENCHMARK_GITEA_TOKEN` and `BRAIN_QUERY_TOKEN` through your secret store. Create a private JSON scenario file with line ranges from documents of different sizes.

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

The harness checks equality of the excerpts and counts HTTP response tokens and client output tokens separately.

## Search workflow with known source paths

Use the same Gitea branch and setup as above, plus PyYAML. Give the harness a private JSON file with the expected first hit for each query. The direct client uses the supplied source paths and excerpts.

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

Measure local server processes with `--gitea-pid` and `--query-pid`.

## Other harnesses

| Script | Use |
| --- | --- |
| `benchmark.py` | Synthetic throughput and refresh checks. Use `--requests 0` for functional checks or `--settings` to test different TOML settings. |
| `compare.py` | Compare two binaries using `--before` and `--after` for broad searches and batched targets. |
| `live_release.py` | Compare two builds on real repository data with response equivalence checks. [Commands](../PERFORMANCE.md#reproduce-the-release-comparison) |
| `audit_benchmark.py`, `audit_allocations.py` | Compare two binaries on public corpora. The allocation harness uses macOS profiling tools. |

Use `--help` for script options. For the public-corpus runs, use bare repositories of the [Rust Book](https://github.com/rust-lang/book) at `c976903459e37407cfa6964530ea3469957b3549` and [Kubernetes website](https://github.com/kubernetes/website) at `91e8a7cbcdccfc9139b4fcd967b16710e3fb7f50` with `main` and the selected blobs available locally. [Development checks](../docs/development.md#run-the-checks)
