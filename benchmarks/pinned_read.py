#!/usr/bin/env python3
"""Compare revision-pinned excerpts from Gitea's raw API and the Rust CLI."""

import argparse
import http.client
import json
import os
from pathlib import Path
import ssl
import sys
import tempfile
from urllib.parse import quote, urlsplit


def excerpt(case, revision, text):
    start, end = case["start_line"], case["end_line"]
    parts = text.split("\n")
    lines = [part + "\n" for part in parts[:-1]]
    if parts[-1]:
        lines.append(parts[-1])
    if len(lines) < start:
        raise ValueError("requested lines do not exist")
    selected = []
    remaining = 16 * 1024
    shown_end = start
    truncated = False
    for number, line in enumerate(lines[start - 1:end], start):
        encoded = line.encode()
        fragment = encoded[:remaining].decode(errors="ignore")
        if fragment:
            selected.append(fragment)
            shown_end = number
        remaining -= len(fragment.encode())
        if len(encoded) != len(fragment.encode()):
            truncated = True
            break
    return {
        "revision": revision, "stale": False,
        "result": {"path": case["path"], "start_line": start, "end_line": shown_end,
                   "total_lines": len(lines), "text": "".join(selected),
                   "truncated": truncated or end > len(lines)},
    }


def direct_worker(url, repository, revision, tokenizer=None):
    endpoint = urlsplit(url)
    if endpoint.scheme == "https":
        transport = http.client.HTTPSConnection
    elif endpoint.scheme == "http" and endpoint.hostname in {"localhost", "127.0.0.1", "::1"}:
        transport = http.client.HTTPConnection
    else:
        raise ValueError("Gitea URL must use HTTPS or loopback HTTP")
    case = json.load(sys.stdin)
    path = quote(case["path"], safe="/")
    client = transport(endpoint.hostname, endpoint.port, timeout=10)
    try:
        address = f"{endpoint.path.rstrip('/')}/api/v1/repos/{repository}/raw/{path}?ref={revision}"
        client.request("GET", address, headers={"Authorization": f"token {os.environ['BENCHMARK_GITEA_TOKEN']}"})
        response = client.getresponse()
        if response.status != 200:
            raise RuntimeError(f"Gitea returned HTTP {response.status}")
        raw = response.read(32 * 1024 * 1024 + 1)
        if len(raw) > 32 * 1024 * 1024:
            raise RuntimeError("Gitea file exceeded benchmark size limit")
        text = raw.decode()
    finally:
        client.close()
    if tokenizer:
        import tiktoken

        encoding = tiktoken.get_encoding(tokenizer)
        print(json.dumps({"bytes": len(raw), "tokens": len(encoding.encode_ordinary(text))}))
    else:
        print(json.dumps(excerpt(case, revision, text), ensure_ascii=False, sort_keys=True, separators=(",", ":")))
        print(f"response_body_bytes={len(raw)}", file=sys.stderr)


def query_wire(args, cases, count, verify):
    endpoint = urlsplit(args.query_url)
    if endpoint.scheme == "https":
        trust = ssl.create_default_context(cafile=args.query_ca)
        client = http.client.HTTPSConnection(endpoint.hostname, endpoint.port, context=trust, timeout=10)
    elif endpoint.scheme == "http" and endpoint.hostname in {"localhost", "127.0.0.1", "::1"}:
        client = http.client.HTTPConnection(endpoint.hostname, endpoint.port, timeout=10)
    else:
        raise ValueError("Query URL must use HTTPS or loopback HTTP")
    counts = []
    try:
        for case in cases:
            client.request("POST", f"{endpoint.path.rstrip('/')}/v1/read",
                           json.dumps(dict(case, revision=args.revision)),
                           {"Authorization": f"Bearer {os.environ['BRAIN_QUERY_TOKEN']}",
                            "Content-Type": "application/json"})
            response = client.getresponse()
            if response.status != 200:
                raise RuntimeError("query service returned an HTTP error")
            raw = response.read(16 * 1024 * 1024 + 1)
            if len(raw) > 16 * 1024 * 1024:
                raise RuntimeError("query response exceeded benchmark size limit")
            projected = json.loads(raw)
            projected["result"].pop("url", None)
            canonical = json.dumps(projected, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
            verify(case, (canonical + "\n").encode())
            counts.append({"bytes": len(raw), "tokens": count(raw)})
    finally:
        client.close()
    return counts


def main():
    from evidence_workflow import BenchmarkFailure, Capture, measure, output_counter

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda path: Path(path).resolve(), required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--scenario-file", type=Path, required=True)
    parser.add_argument("--gitea-url", required=True)
    parser.add_argument("--gitea-repository", required=True)
    parser.add_argument("--query-url", required=True)
    parser.add_argument("--query-ca", type=Path, help="CA file for the query service client")
    parser.add_argument("--revision", required=True)
    parser.add_argument("--samples", type=int, default=120)
    parser.add_argument("--rss-samples", type=int, default=24)
    parser.add_argument("--tokenizer", default="o200k_base")
    args = parser.parse_args()
    cases = json.loads(args.scenario_file.read_text())
    if not cases or len(cases) > args.samples or args.rss_samples < 1:
        parser.error("sample counts must cover the scenario file")
    if len(args.revision) not in (40, 64) or any(c not in "0123456789abcdef" for c in args.revision):
        parser.error("supply a full lowercase commit SHA")
    if not os.environ.get("BENCHMARK_GITEA_TOKEN") or not os.environ.get("BRAIN_QUERY_TOKEN"):
        parser.error("set BENCHMARK_GITEA_TOKEN and BRAIN_QUERY_TOKEN")

    gitea_env = dict(os.environ)
    gitea_env.pop("BRAIN_QUERY_TOKEN", None)
    query_env = dict(os.environ, BRAIN_QUERY_URL=args.query_url)
    query_env.pop("BENCHMARK_GITEA_TOKEN", None)
    if args.query_ca:
        query_env["SSL_CERT_FILE"] = str(args.query_ca.resolve())

    def direct(run, case, tokenizer=None):
        return run(sys.executable, "-B", Path(__file__).resolve(), "--direct-worker", args.gitea_url,
                   args.gitea_repository, args.revision, *((tokenizer,) if tokenizer else ()),
                   input_bytes=json.dumps(case).encode())

    def query(run, case):
        return run(args.binary, "query", "--compact", "read", case["path"], "--at", args.revision,
                   "--lines", f"{case['start_line']}:{case['end_line']}")

    with tempfile.TemporaryDirectory(prefix="pinned-read-", dir=args.scratch) as root:
        size_field, count = output_counter(args.tokenizer, Path(root))
        gitea_env["TIKTOKEN_CACHE_DIR"] = os.environ["TIKTOKEN_CACHE_DIR"]
        def case_key(case):
            return case["path"], case["start_line"], case["end_line"]

        expected = {case_key(case): direct(Capture(gitea_env), case) for case in cases}

        def verify(case, result):
            if expected[case_key(case)] != result:
                raise BenchmarkFailure("read outputs differ; token and timing results are invalid")

        direct_result = measure(args, gitea_env, cases, direct, verify, size_field, count)
        rust_result = measure(args, query_env, cases, query, verify, size_field, count)
        direct_wire = [json.loads(direct(Capture(gitea_env), case, args.tokenizer)) for case in cases]
        rust_wire = query_wire(args, cases, count, verify)
        repeats, remainder = divmod(args.samples, len(cases))
        for result, raw in ((direct_result, direct_wire), (rust_result, rust_wire)):
            for field in ("bytes", "tokens"):
                total = sum(row[field] for row in raw) * repeats + sum(row[field] for row in raw[:remainder])
                result[f"mean_raw_http_body_{field}"] = round(total / args.samples, 1)
    print(json.dumps({"workflows_per_mode": args.samples, "distinct_reads": len(cases),
                      "tokenizer": args.tokenizer, "byte_identical_client_output": True,
                      "direct_gitea": direct_result, "rust_compact": rust_result}, indent=2))


if __name__ == "__main__":
    os.umask(0o077)
    try:
        if len(sys.argv) > 1 and sys.argv[1] == "--direct-worker":
            direct_worker(*sys.argv[2:])
        else:
            main()
    except (OSError, ValueError, RuntimeError, KeyError, TypeError, http.client.HTTPException):
        sys.exit("Pinned-read benchmark failed during setup, retrieval or evidence verification.")
