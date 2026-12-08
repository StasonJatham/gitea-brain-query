#!/usr/bin/env python3
"""Measure a release binary using fixed synthetic and real Git corpora."""

import argparse
import concurrent.futures
import hashlib
import http.client
import json
import math
from pathlib import Path
import subprocess
import tempfile
import time

from benchmark import fixture, git, ready, request, request_once, service, wait_for
from compare import track

TERMS = ("cluster", "service", "dashboard", "database", "recovery", "operations", "node",
         "runbook", "guide", "status", "storage", "startup", "health", "reports", "index", "maintenance")
KUBE_TERMS = ("pod", "node", "controller", "cluster", "service", "kubelet", "scheduler",
              "deployment", "resource", "configuration", "container", "security", "network",
              "storage", "namespace", "availability")
BOOK_TERMS = ("ownership", "lifetime", "borrowing", "trait", "iterator", "type", "pattern",
              "function", "thread", "vector", "string", "error", "reference", "match", "struct",
              "Result", "Cargo", "heap", "async", "mutex", "closure", "module", "macro")


def request_spec(number, kind):
    if kind == "exact":
        return "/v1/target", {"query": f"system-{number % 160}"}
    if kind == "batch":
        return "/v1/targets", {"queries": [f"system-{(offset + number) % 160}" for offset in range(100)]}
    if kind == "narrow":
        text = f"lookupkey{number:05d}"
    elif kind == "book":
        text = BOOK_TERMS[number % len(BOOK_TERMS)]
    elif kind.startswith("kube"):
        left = number % len(KUBE_TERMS)
        right = (left + 1 + number // len(KUBE_TERMS) % (len(KUBE_TERMS) - 1)) % len(KUBE_TERMS)
        text = KUBE_TERMS[left] if kind == "kube" else f"{KUBE_TERMS[left]} {KUBE_TERMS[right]}"
    elif kind == "repeated":
        text = "cluster service"
    else:
        left = number % len(TERMS)
        right = (left + 1 + number // len(TERMS) % (len(TERMS) - 1)) % len(TERMS)
        text = f"{TERMS[left]} {TERMS[right]}"
    return "/v1/docs", {"query": text, "limit": 5}


def load(port, kind, clients, calls):
    def generate(slot):
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        results = []
        try:
            for number in range(slot, calls, clients):
                path, body = request_spec(number, kind)
                started = time.perf_counter_ns()
                status, value, size = request(connection, path, body)
                elapsed = (time.perf_counter_ns() - started) / 1e6
                if status == 200 and kind in ("exact", "batch"):
                    assert value["result"], value
                results.append((elapsed, status, size))
        finally:
            connection.close()
        return results

    start = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(clients) as pool:
        results = [entry for group in pool.map(generate, range(clients)) for entry in group]
    duration = time.monotonic() - start
    times = sorted(elapsed for elapsed, _, _ in results)
    replies = sum(status == 200 for _, status, _ in results)
    return {
        "calls": calls, "clients": clients, "ok": replies,
        "requests_per_second": round(replies / duration, 1),
        "response_bytes_per_call": round(sum(size for _, _, size in results) / calls, 1),
        **{f"p{p}_ms": round(times[math.ceil(calls * p / 100) - 1], 3) for p in (50, 95, 99)},
    }


def checksum(port, jobs):
    samples = []
    for kind in jobs:
        for i in range(240 if kind in {"broad", "kube-pair"} else 12):
            path, body = request_spec(i, kind)
            status, data, _ = request_once(port, path, body)
            assert status == 200, (kind, status, data)
            samples.append(data["result"])
    return hashlib.sha256(json.dumps(samples, sort_keys=True).encode()).hexdigest()


def measure(args, binary, folder, count, bare, revision, corpus=None):
    if corpus == "kubernetes":
        include = 'documents = ["content/en/docs"]\n'
        workloads = [("kube", 12, 1800), ("kube-pair", 12, 900)]
    elif corpus == "rust-book":
        include = 'documents = ["src", "README.md"]\n'
        workloads = [("book", 12, 2400)]
    else:
        include = None
        workloads = [
            ("exact", 16, 3000), ("batch", 4, 400), ("narrow", 16, 1200),
            ("repeated", 16, 480), ("broad", 16, 600 if count < 10_000 else 240),
        ]
    settings = "[sqlite]\n"
    if corpus is None or corpus == "kubernetes":
        settings += "search_cache_entries = 0\n"
    if args.tuning:
        settings += args.tuning + "\n"

    source = f'kind = "git"\ngit_dir = {json.dumps(str(bare))}\nbranch = "main"\nweb_url = "https://gitea.example.org/fixture/knowledge"'
    started = time.monotonic()
    with service(binary, folder, source, settings, include=include, refresh_seconds=30) as (port, pid):
        wait_for(port, lambda client: ready(client, revision))
        cold_ms = round((time.monotonic() - started) * 1000, 1)
        parity = checksum(port, [kind for kind, _, _ in workloads])
        data = {
            "fixture_revision": revision,
            "request_fingerprint": parity,
            "cold_ready_ms": cold_ms, "sqlite_bytes": (folder / "index.sqlite3").stat().st_size,
            "workloads": {},
        }
        for kind, clients, calls in workloads:
            data["workloads"][kind] = track(pid, lambda: load(port, kind, clients, calls))
        if args.profile and corpus is None and count == args.scales[0] and binary == args.binary:
            sample_path = args.scratch / f"{args.label}-sample.txt"
            profile = subprocess.Popen(
                ["sample", str(pid), "3", "1", "-mayDie", "-file", sample_path],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            try:
                while profile.poll() is None:
                    load(port, "broad", 16, 300)
            finally:
                profile.wait(timeout=10)
            data["sample_saved"] = profile.returncode == 0 and sample_path.exists()
            with (args.scratch / f"{args.label}-heap.txt").open("w") as heap:
                status = subprocess.run(["heap", "-s", str(pid)], stdout=heap, stderr=subprocess.STDOUT, timeout=15)
            data["heap_saved"] = status.returncode == 0
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--baseline", type=lambda p: Path(p).resolve())
    parser.add_argument("--tuning", help="additional TOML keys in the sqlite table")
    parser.add_argument("--kubernetes", type=lambda p: Path(p).resolve())
    parser.add_argument("--scratch", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--book", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--scales", nargs="+", type=int, default=[4600, 16000])
    parser.add_argument("--label", default="audit")
    parser.add_argument("--profile", action="store_true")
    args = parser.parse_args()
    if any(count < 160 for count in args.scales):
        parser.error("synthetic scales must have at least 160 documents")
    output = {}
    with tempfile.TemporaryDirectory(prefix="rust-audit-", dir=args.scratch) as root:
        root = Path(root)
        corpora = []
        for count in args.scales:
            fixture_dir = root / str(count)
            fixture_dir.mkdir()
            _, bare, revision = fixture(fixture_dir, count, 0)
            corpora.append((str(count), count, bare, revision, None))
        for name, bare in (("rust-book", args.book), ("kubernetes", args.kubernetes)):
            if bare is not None:
                revision = git("--git-dir", bare, "rev-parse", "refs/heads/main").decode().strip()
                corpora.append((name, None, bare, revision, name))
        comparisons = [("candidate", args.binary)]
        if args.baseline:
            comparisons.insert(0, ("baseline", args.baseline))
        for label, binary in comparisons:
            output[label] = {}
            for name, count, bare, revision, corpus in corpora:
                output[label][name] = measure(
                    args, binary, root / f"service-{label}-{name}", count, bare, revision, corpus,
                )
        if args.baseline:
            for name, _, _, _, _ in corpora:
                assert output["baseline"][name]["request_fingerprint"] == output["candidate"][name]["request_fingerprint"], name
    print(json.dumps(output, indent=2))


if __name__ == "__main__":
    main()
