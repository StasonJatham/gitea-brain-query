#!/usr/bin/env python3
"""Compare two release binaries against an identical disposable repository."""

import argparse
import concurrent.futures
import http.client
import json
import math
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from benchmark import fixture, measure, query, ready, request, request_once, service, wait_for


def resources(pid):
    user, system, rss = subprocess.check_output(
        ["ps", "-p", str(pid), "-o", "utime=,stime=,rss="], text=True,
    ).split()
    def seconds(value):
        parts = value.split(":")
        return sum(float(part) * 60 ** offset for offset, part in enumerate(reversed(parts)))
    return seconds(user) + seconds(system), int(rss) / 1024


def track(pid, workload):
    stop = threading.Event()
    start_cpu, rss = resources(pid)
    samples = [rss]

    def sample():
        while not stop.wait(0.10):
            _, rss = resources(pid)
            samples.append(rss)

    monitor = threading.Thread(target=sample, daemon=True)
    monitor.start()
    try:
        result = workload()
        end_cpu, rss = resources(pid)
        result["cpu_ms"] = round((end_cpu - start_cpu) * 1000)
        result["peak_sampled_rss_mib"] = round(max(rss, *samples), 2)
        return result
    finally:
        stop.set()
        monitor.join()


def exact_groups(port, groups, batch):
    client = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    timings = []
    try:
        for index in range(groups):
            queries = [f"system-{(offset + index) % 160}" for offset in range(100)]
            started = time.perf_counter_ns()
            if batch:
                code, payload, _ = request(client, "/v1/targets", {"queries": queries})
                assert code == 200 and len(payload["result"]) == len(queries), (code, payload)
            else:
                for text in queries:
                    code, payload, _ = request(client, "/v1/target", {"query": text})
                    assert code == 200 and payload["result"]["id"] == text, (code, payload)
            timings.append((time.perf_counter_ns() - started) / 1e6)
        timings.sort()
        return {
            "workload": "exact_groups", "groups": groups, "lookups_per_group": 100,
            "p50_ms": round(timings[math.ceil(groups * 0.50) - 1], 3),
            "p95_ms": round(timings[math.ceil(groups * 0.95) - 1], 3),
            "p99_ms": round(timings[math.ceil(groups * 0.99) - 1], 3),
        }
    finally:
        client.close()


def run(args, root):
    _, bare, revision = fixture(root, args.docs, 0)
    src = f'kind = "git"\ngit_dir = {json.dumps(str(bare))}\nbranch = "main"\nweb_url = "https://gitea.example.org/fixture/knowledge"'
    texts = ("cluster service", "lookupkey00130", "dashboard recovery", "missingterm")
    result = {}
    expectations = []
    for label, binary in (("before", args.before), ("after", args.after)):
        settings = "[sqlite]\nsearch_cache_entries = 0"
        with service(binary, root / label, src, settings) as (port, pid):
            wait_for(port, lambda client: ready(client, revision))
            # Warm the SQLite page caches with the same searches used for result comparison.
            with concurrent.futures.ThreadPoolExecutor(4) as pool:
                parity = list(pool.map(lambda text: query(port, "/v1/docs", {"query": text}), texts))
            expectations.append(parity)
            result[label] = {
                "broad_repeated": track(pid, lambda: measure(port, args.requests, 16, "broad", args.docs)),
                "broad_distinct": track(pid, lambda: measure(port, args.requests, 16, "broad_distinct", args.docs)),
            }
            if args.groups:
                if label == "after":
                    batch_parity(port)
                result[label]["target_groups"] = track(
                    pid, lambda: exact_groups(port, args.groups, batch=(label == "after"))
                )
    assert expectations[0] == expectations[1], "Document ranking or excerpts differ"
    print(json.dumps(result, indent=2))


def batch_parity(port):
    queries = [" system-1", "Service 1", "shared", "missing", "system-1"]
    code, batch, _ = request_once(port, "/v1/targets", {"queries": queries})
    assert code == 200, batch
    assert len(queries) == len(batch["result"]), batch
    for text, item in zip(queries, batch["result"]):
        _, expected, _ = request_once(port, "/v1/target", {"query": text})
        assert batch["revision"] == expected["revision"] and batch["stale"] == expected["stale"]
        expected_item = {"result": expected["result"]} if "result" in expected else {"error": expected["error"]}
        assert item == expected_item, (item, expected_item)
    assert request_once(port, "/v1/targets", {"queries": []})[0] == 400
    assert request_once(port, "/v1/targets", {"queries": ["x"] * 101})[0] == 400


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=lambda value: Path(value).resolve(), required=True)
    parser.add_argument("--after", type=lambda value: Path(value).resolve(), required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--docs", type=int, default=4600)
    parser.add_argument("--requests", type=int, default=600)
    parser.add_argument("--groups", type=int, default=0)
    args = parser.parse_args()
    if args.docs < 160 or args.requests < 16 or args.groups < 0:
        parser.error("require at least 160 docs and 16 requests, and a nonnegative group count")
    with tempfile.TemporaryDirectory(prefix="brain-compare-", dir=args.scratch) as root:
        run(args, Path(root))


if __name__ == "__main__":
    main()
