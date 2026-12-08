# Performance

## Cached batch scheduling

The baseline (`debdb5f`) and candidate used Rust 1.96 and the same indexed revision on the Gitea host. Four alternating runs verified complete responses. Each warm run sent 3,000 requests per workload and concurrency level. Cold runs sent 1,500 with the response cache disabled.

A mixed batch resolved a target and searched documents and memory. Fully cached batches now complete on the request thread. A cache miss or source read sends the remaining work to the blocking pool.

| Workload | p50 before → after | p95 before → after | p99 before → after | Requests/s before → after | Service CPU before → after |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cached mixed, 1 client | 0.088 → 0.066 ms | 0.129 → 0.120 ms | 0.163 → 0.148 ms | 10,451 → 13,658 | 50.0 → 33.3 μs/request |
| Cached mixed, 4 clients | 0.351 → 0.327 ms | 0.636 → 0.614 ms | 0.939 → 0.789 ms | 10,539 → 11,401 | 45.0 → 35.0 μs/request |
| Cached mixed, 8 clients | 0.661 → 0.652 ms | 1.230 → 1.291 ms | 1.538 → 1.699 ms | 11,167 → 11,193 | 45.0 → 33.3 μs/request |
| Uncached mixed, 4 clients | 1.798 → 1.761 ms | 3.584 → 3.732 ms | 5.004 → 4.724 ms | 1,991 → 2,013 | 710 → 703 μs/request |

The cached mixed workload gained 31% throughput with one client. Eight-client throughput was flat with higher tail latency. Catalog-only throughput rose from 11,433 to 15,870 requests/s with one client and fell from 15,609 to 12,336 with four.

A single-client trace of 1,500 mixed batches showed 9,780 → 3,107 futex calls. A separate Heaptrack run counted 154,038 → 153,687 allocations, including startup and shutdown. Cached service RSS stayed near 10.8 MiB. Cache hits made zero read syscalls in this workload. At four clients, cold reads averaged about 12.5 read syscalls per request in both builds.

Optional PGO raised warm single-client mixed throughput from 13,474 to 14,876 requests/s and cold four-client throughput from 2,075 to 2,110. Reported release results use standard Cargo builds. [Rust PGO instructions](https://doc.rust-lang.org/rustc/profile-guided-optimization.html)

To reproduce, use the [release harness](#reproduce-the-release-comparison) with mixed and catalog-only batches and single document queries. Set `--clients 1 4 8` with caching and `--clients 1 4` without it.

## Release comparison

Baseline `85d69bd` and the optimized build used Rust 1.96 on the same Linux Gitea host and verified complete responses against the same revision. Figures are medians of two runs per build, each with 160 fresh CLI invocations.

| Warm loopback document query, fresh CLI | Before | After |
| --- | ---: | ---: |
| p50 | 4.236 ms | 1.079 ms |
| p95 | 5.024 ms | 1.844 ms |
| p99 | 5.620 ms | 2.926 ms |
| Mean client CPU | 4.133 ms | 0.938 ms |
| Peak client RSS in the profiled request | 7.66 MiB | 6.89 MiB |
| Heap allocation calls in the profiled request | 2,511 | 232 |
| `openat` calls in the profiled request | 162 | 11 |

`strace` identified certificate-store reads on loopback HTTP and Heaptrack counted allocations. The CLI now uses the calling thread and loads trust roots only for HTTPS.

On the matched HTTPS read workload, enabling `TCP_NODELAY` on accepted TLS sockets reduced the Rust client's p95 from **46.07 ms to 4.62 ms**. Both runs used the same trust roots and evidence. [Direct Gitea comparison](benchmarks/RESULTS.md)

## Server workloads

Each run measured 1,000 requests per workload at one and four concurrent clients. These are four-client results with the search response cache disabled.

| Workload | p95 before → after | Requests/s before → after | Service CPU before → after |
| --- | ---: | ---: | ---: |
| Broad document search | 2.19 → 2.20 ms | 3,264 → 3,287 | 0.40 → 0.39 ms/request |
| Path-scoped search | 4.34 → 4.39 ms | 1,794 → 1,792 | 0.77 → 0.78 ms/request |
| Memory search | 1.82 → 1.87 ms | 4,080 → 3,817 | 0.31 → 0.33 ms/request |
| Mixed batch | 3.63 → 3.74 ms | 2,024 → 2,003 | 0.70 → 0.69 ms/request |

Uncached SQLite search drove server cost even with warm OS caches. An 8 MiB mapping removed most of the roughly 23 read syscalls per path-scoped query, added about 7.4 MiB RSS, and barely changed latency. Scoped ranking and thin LTO had mixed results. Service peak RSS varied across runs.

## Reproduce the release comparison

Build both revisions with `cargo build --release --locked` and run each on the same indexed commit and service settings. Keep the token and scenario file private. The harness reads Linux CPU, RSS, and I/O counters.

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

Use `--expect-fingerprints "$BASELINE_EVIDENCE"` for the candidate. Repeat with `search_cache_entries = 0` for uncached search. Run `strace -f -e trace=openat` and `heaptrack` separately from timing and keep profiler output private.
