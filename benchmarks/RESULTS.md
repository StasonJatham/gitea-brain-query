# Live Gitea benchmark

Each client received the same repository path, full commit SHA, and line range. The direct client fetched the pinned raw file from Gitea over HTTPS and extracted the requested lines. The Rust client read the same lines from an isolated query service over loopback HTTPS on the production Gitea host. Both printed byte-identical JSON with the excerpt and its provenance.

| Per pinned read | Direct Gitea API + extraction | Rust CLI `--compact` |
| --- | ---: | ---: |
| p50 client latency | 58.298 ms | 4.235 ms |
| p95 client latency | 64.169 ms | 4.616 ms |
| p99 client latency | 71.381 ms | 5.002 ms |
| Timed reads/s | 17.0 | 237.9 |
| Mean client CPU | 38.964 ms | 2.275 ms |
| Peak client RSS | 23.742 MiB | 8.430 MiB |
| HTTP requests | 1 | 1 |
| Mean raw HTTP response bytes | 13,940.3 | 1,177.0 |
| Mean raw HTTP response tokens | 3,032.8 | 317.2 |
| Mean extracted client output tokens | 250.2 | 250.2 |

The benchmark ran 120 reads per client across 12 documents sampled by size. Client timings include a fresh process, HTTPS request, and extraction. RSS was measured in 24 separate runs. The direct Python client used Gitea's live routed endpoint and the Rust CLI used a local HTTPS listener. The comparison measures those workflows and includes their transport and client costs. Both clients used the same trust bundle. Tokens were counted with `o200k_base`.

## Compact search batches

The same 32 mixed batches searched for documents and memory and looked up a target. Standard JSON averaged **1,649.2 tokens**. `--compact` averaged **944.6 tokens** after omitting repeated URLs and null fields. Adding `--snippet-chars 80` averaged **832.0 tokens** and shortened the excerpts. The compact output retains the revision, source paths, and line numbers so agents can fetch more text when needed.

[Reproduce the matched read benchmark](README.md#matched-pinned-read-comparison) · [Before-and-after runtime measurements](../PERFORMANCE.md)
