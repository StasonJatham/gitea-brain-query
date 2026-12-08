# Live Gitea benchmark

Measured on the production Gitea host against a real private repository. The direct client used the live HTTPS API. The Rust 0.2.0 candidate used a warmed SQLite snapshot and a loopback listener on the same host. Both paths returned evidence from the same commit.

Each workflow retrieved one document excerpt, one memory record and one catalog target with its access record. The direct client fetched the branch revision and four pinned raw files using one HTTP client per workflow. It started with known paths and a known line number. The Rust client searched for the document and memory record and resolved the target by ID. The batch ran those same three operations against one snapshot.

| Metric | Direct Gitea API | Separate Rust CLI calls | Rust batch |
| --- | ---: | ---: | ---: |
| Median elapsed time | 100.604 ms | 13.417 ms | 4.496 ms |
| p95 elapsed time | 125.451 ms | 16.219 ms | 5.576 ms |
| Mean client CPU per workflow | 50.962 ms | 12.534 ms | 4.278 ms |
| Mean daemon CPU per workflow | 14.438 ms | 0.438 ms | 0.188 ms |
| Peak client process RSS | 23.211 MiB | 7.836 MiB | 7.797 MiB |
| Peak sampled daemon RSS | 182.4 MiB | 10.0 MiB | 10.0 MiB |
| HTTP requests per workflow | 5 | 3 | 1 |
| Mean HTTP response body bytes | 137,138.5 | 1,914 | 1,833 |
| Mean client stdout tokens | 147.5 | 659.5 | 604.5 |
| Mean raw Gitea HTTP response tokens | 35,496 | — | — |

- **Timing.** Four real workflows, 160 sequential runs per mode after warm-up, and 24 further runs per mode for RSS. Elapsed time includes fresh CLI process startup, requests, local extraction by the Python direct client, and result decoding. Index builds were outside the timed runs.
- **Resources.** Client CPU includes user and system time from the client subprocesses. Daemon CPU and RSS cover the Gitea process or the Rust service process. Proxy and child process usage are outside the daemon measurements. The live Gitea process also serves other traffic.
- **Context size.** Counts use `o200k_base`. The raw Gitea bodies averaged 35,496 tokens. The direct client reduced them to 147.5 tokens using the excerpts and paths supplied by the workflow. The batch returned 604.5 tokens with ranked snippets, structured metadata and commit-pinned links.

These figures include the transport used by each workflow. They describe the measured host and clients. [Reproduce the comparison on your own repository](README.md#live-gitea-api-comparison)
