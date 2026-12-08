# Rust query service performance audit

## Results

Apple M4, arm64 macOS, Rust 1.96.0 release builds, and loopback HTTP. Each comparison used the same immutable Git revision, source data, request sequence and concurrency. The synthetic and Kubernetes runs disabled the persistent response cache. The Rust Book run kept it enabled. The precomputed ranking cache was enabled for the candidate. Query latency includes the client and JSON decoding. The same calls completed successfully and all response fingerprints matched.

| Workload | p50 before → after | p95 before → after | p99 before → after | Requests/s before → after | Service CPU before → after | Peak sampled RSS before → after |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4,600 documents, distinct broad searches | 41.61 → 3.83 ms | 46.97 → 7.42 ms | 49.30 → 8.82 ms | 383 → 3,872 | 3.08 → 0.33 s | 16.61 → 16.25 MiB |
| 16,000 documents, distinct broad searches | 141.15 → 7.83 ms | 150.19 → 14.21 ms | 155.51 → 16.37 ms | 113 → 1,823 | 4.15 → 0.28 s | 16.67 → 18.38 MiB |
| 16,000 documents, repeated broad search | 16.61 → 2.08 ms | 29.41 → 2.81 ms | 29.86 → 3.18 ms | 730 → 7,448 | 0.65 → 0.07 s | 16.58 → 18.25 MiB |
| 16,000 documents, batches of 100 exact lookups | 1.90 → 0.97 ms | 2.00 → 3.17 ms | 2.40 → 5.48 ms | 2,063 → 2,917 | 0.22 → 0.02 s | 16.50 → 18.11 MiB |
| Kubernetes English docs, single terms | 1.14 → 1.06 ms | 2.24 → 2.33 ms | 3.33 → 3.07 ms | 9,135 → 9,652 | 0.42 → 0.41 s | 16.72 → 16.77 MiB |
| Kubernetes English docs, term pairs | 3.55 → 3.62 ms | 6.32 → 6.67 ms | 8.06 → 7.88 ms | 3,186 → 3,215 | 0.59 → 0.59 s | 16.94 → 16.86 MiB |
| Rust Book, repeated document queries | 0.65 → 0.66 ms | 1.51 → 1.58 ms | 2.21 → 2.19 ms | 15,961 → 15,629 | 0.07 → 0.06 s | 14.17 → 13.91 MiB |

For distinct broad searches at 16,000 documents, the same 240 requests ran at **16.1× throughput**, with **10.6× lower p95** and **93% less service CPU time**. The highest sampled resident memory increased by **1.71 MiB**. CPU figures are process user plus system time for a fixed number of requests. They describe total work, since a shorter run can use more CPU per unit of wall time while using less CPU per request.

The mass-lookup fast path improved batch throughput and used less CPU. Its p95 and p99 rose in the 16,000-document comparison. The public corpora had mixed latency results. On 500 warmed Rust Book requests, macOS malloc tracing recorded about **13% fewer allocation events** after caching serialized responses. The post-load live heap sample for the 4,600-document synthetic fixture grew from 2,575 allocations and 2.23 MiB to 2,968 allocations and 2.86 MiB, which includes the ranking data.

The 16,000-document startup-to-ready time, including the initial index build, was 1.100 s before and 1.208 s after. SQLite file sizes matched for every corpus. The 4,601-document source integration fixture transferred 29.28 MiB once in Gitea API mode and made no network archive download in direct Git mode. Warm queries read from the published snapshot. These measurements cover service CPU, sampled RSS, process allocation events, payload size and index build time. They include no production LAN measurements.

## Changes supported by profiling

- **Weighted document ranking.** macOS stack samples identified FTS5 position decoding and BM25 scoring in the broad-query hot path. SQLite now supplies single-token weights during snapshot load. Simple conjunctions combine those weights and keep a bounded shortlist. SQLite scores ambiguous rankings using its native floating-point behavior and builds excerpts. Complex expressions and large tie sets use native ranking. The score cache is configurable through `sqlite.rank_cache_mib` with a 4 MiB default budget for score arrays. [SQLite FTS5](https://www.sqlite.org/fts5.html)
- **Cached query responses.** Small target catalogs use immutable, bounded caches of serialized JSON. Larger catalogs keep their SQLite lookup path. Cached exact lookups avoid a blocking worker hop. The document response cache shares serialized JSON across callers. Target aliases, per-item errors, body limits and revision pinning have the same API behavior.
- **Indexing and shutdown.** Git archive reading is buffered. The indexer reuses an entry buffer and borrows document titles during insertion. The refresh worker holds the index lock until it exits, so another process cannot claim the same index while a refresh is still finishing.
- **Dependency maintenance.** The bundled SQLite bindings were updated to `libsqlite3-sys 0.39.1`, the LRU cache to `lru 0.18.5`, and the YAML parser to the YAML Organization’s maintained `yaml_serde`. The final RustSec audit passed across 183 locked dependencies. [SQLite advisory](https://rustsec.org/advisories/RUSTSEC-2026-0459.html) · [LRU advisory](https://rustsec.org/advisories/RUSTSEC-2026-0253.html) · [YAML advisory](https://rustsec.org/advisories/RUSTSEC-2024-0449.html)

## Experiments and remaining costs

- A rank prototype exposed two floating-point near ties in the expanded parity set. The shortlist rescorer restored the native result order. The paired final run checked all 240 distinct term pairs for each broad workload, plus target, batch, narrow, repeated and public-corpus queries.
- Thin LTO with one codegen unit reduced the earlier candidate binary from roughly 7.6 MiB to 6.6 MiB. It gave mixed latency results and no material broad-search CPU improvement. PGO trained on the fixture and both public corpora also gave mixed results. The standard portable release profile remains the default. [Cargo release profiles](https://doc.rust-lang.org/cargo/reference/profiles.html) · [Rust PGO](https://doc.rust-lang.org/rustc/profile-guided-optimization.html)
- Testing 64 MiB of SQLite memory mapping on the final 4,600-document build improved broad p95 from 7.42 to 6.82 ms in the observed runs. Peak RSS rose from 16.25 to 46.59 MiB. The shipped default keeps mapping disabled and exposes the setting for other hosts.
- Searches outside the score cache still spend time in FTS5 scoring and excerpt generation. Large batch tails still include response encoding and HTTP scheduling. Explicit SIMD, an alternate allocator and architecture-specific build flags would complicate portability. The retained changes address the larger measured costs with the standard allocator, safe Rust and standard release settings.

## Reproduce

Keep a copy of the pre-audit release binary. Build the candidate in release mode. Use bare Git checkouts on local storage and pin their `main` refs to the desired revisions. The public comparison used Rust Book commit `c976903459e37407cfa6964530ea3469957b3549` and Kubernetes website commit `91e8a7cbcdccfc9139b4fcd967b16710e3fb7f50` with only English docs indexed. For a filtered bare clone, fetch the selected document blobs before running the service in direct Git mode. [The Rust Book](https://github.com/rust-lang/book) · [Kubernetes website](https://github.com/kubernetes/website)

```sh
cargo build --workspace --release --locked
python3 scripts/audit_benchmark.py \
  --baseline /path/to/before \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage \
  --book /path/to/book.git \
  --kubernetes /path/to/kubernetes-website.git
```

Add `--profile` on macOS to collect a three-second CPU sample and a live heap snapshot from the candidate. Add `--tuning mmap_mib=64` to an independent run to compare page mapping. To measure allocations separately on macOS, run the following command.

```sh
python3 scripts/audit_allocations.py \
  --baseline /path/to/before \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage \
  --book /path/to/book.git
```

### Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --workspace --release --locked
cargo audit
python3 scripts/benchmark.py \
  --binary target/release/gitea-brain-query \
  --scratch /path/to/disposable/storage --requests 0
```

Rust unit tests cover score ordering, cutoff ties, query quoting, snapshot rotation, cache expiry and archive byte limits. The source integration test covers authenticated queries, Git and Gitea source parity, refresh failure and recovery, stale expiry, startup from a cached index and removal of abandoned staging files. The audit benchmark compares response fingerprints between builds and reports request counts for each workload. Production GitBrain deployment and LAN latency are separate verification steps.

## Agent Git workflow and CLI latency

The release binary passed the Git workflow test with 4,600 documents and 4,600
memory records. A pushed feature branch stayed outside the index. After its
merge into `main`, the first successful queries for both new records arrived
1.34 s after the local push began. The fixture checks the branch every second.

| CLI workload | p95 | Slowest of 40 |
| --- | ---: | ---: |
| Documents | 90.01 ms | 90.33 ms |
| Memory | 89.91 ms | 90.43 ms |
| Broad memory | 90.29 ms | 94.04 ms |

These are loopback measurements from fresh Rust CLI processes with Rust 1.96 on
Apple M4. Reproduce them with the [agent workflow test](README.md#reproduce-the-agent-workflow)
and set `--p95-budget-ms 1000` to enforce a sub-second p95.

## Earlier comparisons

### Measured on Apple M4

Release build, loopback HTTP, 4,601 synthetic documents, 160 systems, and 600 requests per workload. The table shows direct Git mode with 16 clients.

| Workload | p95 | p99 |
| --- | ---: | ---: |
| Exact system lookup | 2.20 ms | 2.91 ms |
| Document search for distinct terms | 2.80 ms | 3.55 ms |
| Repeated broad search | 2.65 ms | 8.73 ms |
| Mixed exact and repeated document searches | 1.91 ms | 2.71 ms |
| Broad search with result caching disabled | 66.60 ms | 67.15 ms |

The baseline single-reader index reached 89.81 ms p99 for concurrent broad searches with no result caching. The tuned index with two search readers reached 67.15 ms p99 on the same query with caching disabled. The slower requests in that uncached run stayed under 112 ms.

The SQLite file was 34.82 MiB. Direct Git refreshed it in 338 ms with zero archive downloads. The mock API refreshed it in 329 ms and transferred 29.28 MiB. Post-run RSS was 33.6 MiB in Git mode and 42.4 MiB in API mode. These numbers characterize a local synthetic dataset. Production corpus and LAN latency require measurements on the deployment host.


### Before-and-after performance comparison

On Apple M4, both builds served the same 4,601 fixture documents over loopback. Broad search ran with 16 clients and the persistent result cache disabled. The target workload covered 100 groups of 100 exact lookups, using sequential HTTP requests before and one batch request per group after. CPU figures are process user plus system time. RSS is sampled during each workload after indexing.

| Workload | p95 before → after | Service CPU before → after | Sampled peak RSS before → after |
| --- | ---: | ---: | ---: |
| Concurrent identical broad search | 88.50 → 5.84 ms | 4.25 → 0.19 s | 26.84 → 15.27 MiB |
| Concurrent distinct broad searches | 74.55 → 58.40 ms | 4.28 → 3.14 s | 45.14 → 16.17 MiB |
| Groups of 100 exact lookups | 9.91 → 0.85 ms | 0.30 → 0.05 s | 45.23 → 16.33 MiB |

Across all three workloads, measured service CPU dropped from 8.83 s to 3.38 s and the highest sampled RSS fell from 45.23 MiB to 16.33 MiB. The comparison also checks result parity for document rankings and for batch hits, aliases, misses and ambiguous lookups. Run it with the original and updated release binaries:

```sh
python3 scripts/compare.py --before /path/to/old/binary   --after target/release/gitea-brain-query --scratch /path/to/disposable/storage   --groups 100
```

### Legacy Gitea client comparison

The benchmark ran the legacy `ops-brain` client and its accepted query code against the same Gitea-shaped fixture as the Rust service. The fixture held 4,600 knowledge documents, 160 systems and roughly 118 MiB of expanded Ops files. The runs used 40 sequential samples per path over loopback on Apple M4. The fixture supplied synthetic credentials and supported the old client's filtered archive requests.

| Operation | Legacy CLI p95 | Rust via fresh curl p95 | Rust via persistent HTTP p95 | Legacy Gitea payload per call |
| --- | ---: | ---: | ---: | ---: |
| Compact target lookup | 1,137.95 ms | 7.03 ms | 0.133 ms | 29.63 MiB |
| Document lookup | 110.51 ms | 7.15 ms | 0.176 ms | 50.05 KiB |
| Known-file raw read | 57.74 ms | — | — | 5.77 KiB |

The Rust service took 448 ms to start and index the fixture. It downloaded one 29.63 MiB archive and used zero Gitea requests during the measured warm queries. The legacy client downloaded one archive for each target or document query. Its raw file read used branch metadata and one file response.

The benchmark verified the corresponding target ID, access method, document path and commit. The legacy target response includes additional procedure context, and its document lookup searches titles and paths. Rust returns a smaller target record and full-text snippets. The latency figures measure the fixture, including caller startup for both CLI columns.

To reproduce, use Python 3.12 or newer with PyYAML and supply the installed legacy module and accepted Git commit.

```sh
python3 scripts/compare_legacy.py \
  --binary target/release/gitea-brain-query \
  --legacy-client /path/to/bin/ops_brain.py \
  --legacy-repo /path/to/approved/ops-brain-checkout \
  --legacy-revision "$ACCEPTED_LEGACY_REVISION" \
  --scratch /path/to/disposable/storage --samples 40
```
