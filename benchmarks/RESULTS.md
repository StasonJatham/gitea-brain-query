# Live Gitea benchmark

Both clients received the same path, commit, and line range and printed byte-identical JSON. The Python client fetched the raw file through Gitea’s routed HTTPS endpoint and extracted the lines locally. The Rust CLI read the same lines from a service listening on loopback HTTPS on the Gitea host.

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

Each client ran 120 reads across 12 documents sampled by size. Timings include process startup, HTTPS, and extraction. Both clients used the same trust bundle. Peak RSS came from 24 separate runs. Token counts use `o200k_base`.

## Compact search batches

Across 32 batches of document, memory, and target lookups, standard JSON averaged **1,649.2 tokens**. `--compact` averaged **944.6** by omitting repeated URLs and null fields. Adding `--snippet-chars 80` averaged **832.0** and shortened the excerpts. All modes preserve the revision, paths, and lines.

[Reproduce the matched read benchmark](README.md#matched-pinned-read-comparison) · [Before-and-after runtime measurements](../PERFORMANCE.md)
