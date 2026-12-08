# Performance

## Cached batch scheduling

Baseline `debdb5f` and the candidate ran with Rust 1.96 on the production Gitea host. Each isolated service used the same real repository revision and an already-built snapshot. An alternating four-run comparison verified the complete responses. Each warm run sent 3,000 requests per workload and concurrency level. Cold runs sent 1,500 requests per workload and level with the response cache disabled.

A mixed batch resolved a catalog target, searched documents, and searched memory. Preparing results from the request's snapshot lets an entirely cached batch finish on the request thread. A cache miss or source read sends the remaining batch work to the blocking pool. The request keeps one concurrency permit and one revision throughout.

| Workload | p50 before → after | p95 before → after | p99 before → after | Requests/s before → after | Service CPU before → after |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cached mixed, 1 client | 0.088 → 0.066 ms | 0.129 → 0.120 ms | 0.163 → 0.148 ms | 10,451 → 13,658 | 50.0 → 33.3 μs/request |
| Cached mixed, 4 clients | 0.351 → 0.327 ms | 0.636 → 0.614 ms | 0.939 → 0.789 ms | 10,539 → 11,401 | 45.0 → 35.0 μs/request |
| Cached mixed, 8 clients | 0.661 → 0.652 ms | 1.230 → 1.291 ms | 1.538 → 1.699 ms | 11,167 → 11,193 | 45.0 → 33.3 μs/request |
| Uncached mixed, 4 clients | 1.798 → 1.761 ms | 3.584 → 3.732 ms | 5.004 → 4.724 ms | 1,991 → 2,013 | 710 → 703 μs/request |

The cached mixed workload sustained **1.31×** the throughput of the baseline with one client. Eight-client throughput was essentially flat, with higher tail latency. In the catalog-only workload, one-client throughput rose from 11,433 to 15,870 requests/s while four-client throughput fell from 15,609 to 12,336 requests/s. Uncached search remains dominated by SQLite.

The single-client trace of 1,500 mixed batches showed **9,780 → 3,107** futex calls. A separate Heaptrack run recorded 154,038 → 153,687 allocation calls, including process startup and shutdown. Cached service peak RSS was about 10.8 MiB in both builds. Warm cache hits generated no read syscalls in the measured workload. Cold mixed reads at four clients averaged about 12.5 read syscalls per request in both builds.

An optional profile-guided build trained on warm and cold requests from the same real corpus. Compared with the standard candidate, single-client cached mixed throughput rose from 13,474 to 14,876 requests/s. Cold four-client mixed throughput moved from 2,075 to 2,110 requests/s. The profile helped most on the warm workload and adds a corpus-dependent build step. Reported release results use standard Cargo builds. [Rust PGO instructions](https://doc.rust-lang.org/rustc/profile-guided-optimization.html)

To reproduce, use the [release comparison harness](#reproduce-the-release-comparison) with a `batch` operation containing `target`, `docs`, and `memory` requests. Add a catalog-only `batch` and a single `docs` request as controls. Use `--clients 1 4 8` with the response cache enabled and `--clients 1 4` with it disabled. Run the syscall trace and allocation profile separately from the timing runs.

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
