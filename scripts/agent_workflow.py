#!/usr/bin/env python3
"""Verify normal Git writes and time authenticated Rust CLI reads."""

import argparse
import json
import math
import os
from pathlib import Path
import subprocess
import tempfile
import time

from benchmark import QUERY_TOKEN, accept, fixture, ready, request_once, service, wait_for


def cli(binary, port, *args, token=QUERY_TOKEN):
    return subprocess.run(
        [binary, "query", *args],
        env=dict(os.environ, BRAIN_QUERY_URL=f"http://127.0.0.1:{port}",
                 BRAIN_QUERY_TOKEN=token, BRAIN_QUERY_TIMEOUT_MS="900"),
        timeout=2, capture_output=True,
    )


def query(binary, port, *args):
    result = cli(binary, port, *args)
    assert result.returncode == 0, (args, result.stderr.decode())
    return json.loads(result.stdout)


def measure(binary, port, commands, samples):
    latency = []
    for i in range(samples):
        started = time.perf_counter_ns()
        response = query(binary, port, *commands(i))
        latency.append((time.perf_counter_ns() - started) / 1e6)
        assert response["result"] and not response["stale"], response
    latency.sort()
    percentiles = {f"p{p}_ms": round(latency[math.ceil(samples * p / 100) - 1], 3)
                   for p in (50, 95, 99)}
    return {**percentiles, "max_ms": round(latency[-1], 3), "samples": samples}


def run(args, root):
    work, bare, _ = fixture(root, args.docs, 0)
    folder = work / "memory"
    folder.mkdir()
    ledger = folder / "history.jsonl"
    initial = [
        {"id": f"entry-{i:05d}", "summary": f"Memorykey{i:05d} checkpoint recovery verified.",
         "scope": ["example"], "ignored": "privatefixturemarker"}
        for i in range(args.memory_records)
    ]

    def write(rows):
        ledger.write_text("\n".join(json.dumps(row) for row in rows) + "\n")

    write(initial)
    (folder / "handoff.md").write_text("# Handoff\n\nhandoffsignature confirmed\n")
    first = accept(work, "Add synthetic memory files")
    source = (f'kind = "git"\ngit_dir = {json.dumps(str(bare))}\nbranch = "main"\n'
              'web_url = "https://gitea.example.org/fixture/knowledge"')
    include = ('documents = ["README.md", "docs"]\nmemory = ["memory"]\n'
               'systems = "catalog/systems"\naccess = "catalog/access"\n')

    with service(args.binary, root / "server", source, "", include=include) as (port, _):
        wait_for(port, lambda client: ready(client, first))
        state = query(args.binary, port, "status")
        assert state["revision"] == first and not state["stale"], state
        denied = cli(args.binary, port, "status", token="not-authorized")
        assert denied.returncode and not denied.stdout and b"401" in denied.stderr
        assert query(args.binary, port, "target", "system-0")["result"]["id"] == "system-0"
        assert len(query(args.binary, port, "targets", "system-0", "system-1")["result"]) == 2

        memory = query(args.binary, port, "memory", "memorykey00000", "--limit", "1")
        item = memory["result"][0]
        assert item["path"] == "memory/history.jsonl" and item["line"] == 1, item
        assert item["url"].endswith(f"/commit/{first}/memory/history.jsonl#L1"), item
        assert query(args.binary, port, "memory", "handoffsignature")["result"][0]["path"] == "memory/handoff.md"
        assert query(args.binary, port, "memory", "privatefixturemarker")["result"] == []
        assert query(args.binary, port, "docs", "memorykey00000")["result"] == []
        assert query(args.binary, port, "memory", "lookupkey00000")["result"] == []

        with ledger.open("a") as stream:
            stream.write(json.dumps({"id": "new-note", "summary": "Newpushsignature added via Git."}) + "\n")
        second = accept(work, "Record a new memory with normal Git")
        wait_for(port, lambda client: ready(client, second))
        new = query(args.binary, port, "memory", "newpushsignature")
        assert new["revision"] == second and not new["stale"], new
        assert new["result"][0]["line"] == args.memory_records + 1, new

        if not args.skip_recovery:
            verified_content = ledger.read_text()
            with ledger.open("a") as stream:
                stream.write("{bad-json\n")
            broken = accept(work, "Validate failure with malformed memory")
            def failed(client):
                from benchmark import request
                _, state, _ = request(client, "/v1/status")
                return state["refresh_failed"] and state["upstream_revision"] == broken
            wait_for(port, failed)
            stale = query(args.binary, port, "memory", "newpushsignature")
            assert stale["revision"] == second and stale["stale"] and stale["result"], stale
            ledger.write_text(verified_content)
            recovered = accept(work, "Restore valid memory")
            wait_for(port, lambda client: ready(client, recovered))
        result = {
            "docs": args.docs, "memory_records": args.memory_records,
            "ledger_bytes": ledger.stat().st_size,
            "verified": "auth, corpus isolation, commit/line provenance, Git push, visibility on indexed revision",
        }
        if not args.skip_recovery:
            result["verified"] += ", malformed update preserves last good data and recovers after repair"
        if args.samples:
            result["cli"] = {
                "docs": measure(args.binary, port, lambda i: ("docs", f"lookupkey{i % args.docs:05d}"), args.samples),
                "memory": measure(args.binary, port, lambda i: ("memory", f"memorykey{i % args.memory_records:05d}"), args.samples),
                "broad_memory": measure(args.binary, port, lambda _: ("memory", "checkpoint recovery"), args.samples),
            }
        print(json.dumps(result, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--docs", type=int, default=4600)
    parser.add_argument("--memory-records", type=int, default=4600)
    parser.add_argument("--samples", type=int, default=40)
    parser.add_argument("--skip-recovery", action="store_true")
    args = parser.parse_args()
    if args.docs < 2 or args.memory_records < 1 or args.samples < 0:
        parser.error("require at least two docs, one memory record and a nonnegative sample count")
    with tempfile.TemporaryDirectory(prefix="brain-agent-workflow-", dir=args.scratch) as root:
        run(args, Path(root))


if __name__ == "__main__":
    main()
