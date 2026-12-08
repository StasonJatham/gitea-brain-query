# Performance

## Release comparison

Baseline `85d69bd` and the optimized build used Rust 1.96 release mode on the same Linux Gitea host. Each isolated service indexed the same real repository revision. The benchmark checked complete responses against the baseline. The table shows medians of two runs per build, with 160 fresh CLI invocations per run.

| Warm loopback document query, fresh CLI | Before | After |
| --- | ---: | ---: |
| p50 | 4.236 ms | 1.079 ms |
| p95 | 5.024 ms | 1.844 ms |
| p99 | 5.620 ms | 2.926 ms |
| Mean client CPU | 4.133 ms | 0.938 ms |
| Peak client RSS in the profiled request | 7.66 MiB | 6.89 MiB |
| Heap allocation calls in the profiled request | 2,511 | 232 |
| `openat` calls in the profiled request | 162 | 11 |

`strace` showed the loopback HTTP client opening the OS certificate store. Heaptrack counted the allocations. The CLI now skips loading roots for validated loopback HTTP URLs and runs the HTTP client on the calling thread. HTTPS verifies certificates with the native trust store. The client enforces response size limits, disables redirects, authenticates requests, and checks revisions where required.

On the matched HTTPS read workload, enabling `TCP_NODELAY` on accepted TLS sockets reduced the Rust client's p95 from **46.07 ms to 4.62 ms**. Both runs used the same trust roots and evidence. [Direct Gitea comparison](benchmarks/RESULTS.md)

## Server workloads

Each run measured 1,000 requests per workload at one and four concurrent clients. These are four-client results with the search response cache disabled.

| Workload | p95 before → after | Requests/s before → after | Service CPU before → after |
| --- | ---: | ---: | ---: |
| Broad document search | 2.19 → 2.20 ms | 3,264 → 3,287 | 0.40 → 0.39 ms/request |
| Path-scoped search | 4.34 → 4.39 ms | 1,794 → 1,792 | 0.77 → 0.78 ms/request |
| Memory search | 1.82 → 1.87 ms | 4,080 → 3,817 | 0.31 → 0.33 ms/request |
| Mixed batch | 3.63 → 3.74 ms | 2,024 → 2,003 | 0.70 → 0.69 ms/request |

Uncached SQLite search remains the main server cost. The timed reads came from the OS cache. Path-scoped searches still made about 23 read syscalls per request. A scoped-rank cache gave mixed results and increased service RSS. An 8 MiB mapping nearly eliminated those syscalls, with about 7.4 MiB more RSS and little latency change in that trial. Thin LTO with one codegen unit showed mixed results. The release uses default SQLite and compiler settings. Service peak RSS varied between runs, and the measurements support a client memory reduction only.

## Reproduce the release comparison

Build both revisions with `cargo build --release --locked`. Run them in turn against the same real repository revision with identical service configuration. Keep the token and workload file private. The harness reads Linux process counters for CPU, RSS, and read I/O.

```json
{
  "http": {"search": [{"op":"docs","body":{"query":"database recovery","limit":5}}]},
  "cli": [{"args":["docs","database recovery","--limit","5"]}]
}
```

```sh
python3 benchmarks/live_release.py --binary "$BIN" --url "$BRAIN_QUERY_URL" \
  --pid "$QUERY_PID" --scenarios "$SCENARIOS" --samples 1000 --clients 1 4 \
  --cli-samples 160 --fingerprints "$BASELINE_EVIDENCE"
```

For the candidate, use `--expect-fingerprints "$BASELINE_EVIDENCE"` in place of `--fingerprints`. Include exact targets, broad and filtered document searches, memory, pinned reads, and mixed batches in the workload. Repeat with `search_cache_entries = 0` to measure uncached search. Run `strace -f -e trace=openat` and `heaptrack` on a representative CLI request separately from timing. Keep profiler output private.
