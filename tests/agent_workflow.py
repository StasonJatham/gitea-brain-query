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

from service_fixture import QUERY_TOKEN, accept, fixture, git, ready, request, service, wait_for


def cli(binary, port, *args, token=QUERY_TOKEN, payload=None):
    return subprocess.run(
        [binary, "query", *args],
        env=dict(os.environ, BRAIN_QUERY_URL=f"http://127.0.0.1:{port}",
                 BRAIN_QUERY_TOKEN=token, BRAIN_QUERY_TIMEOUT_MS="900"),
        input=payload, timeout=2, capture_output=True,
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
         "scope": {"target": "system-0"}, "date": "2026-01-02",
         "status": "active" if i == 0 else "deprecated", "ignored": "privatefixturemarker"}
        for i in range(args.memory_records)
    ]

    def write(rows):
        ledger.write_text("\n".join(json.dumps(row) for row in rows) + "\n")

    write(initial)
    (folder / "handoff.md").write_text("# Handoff\n\nhandoffsignature confirmed\n")
    authority_source = "docs/00-deployment.md"
    (work / authority_source).write_text("# Deployment guide\n\nFixtureapproval is ready.\n")
    (work / "docs" / "01-history.md").write_text("# Deployment history\n\nFixtureapproval from an earlier release.\n")
    (work / "document-metadata.json").write_text(json.dumps({"documents": [
        {"path": authority_source, "authority": "canonical instructions"},
        {"path": "docs/01-history.md", "authority": "historical"},
    ]}))
    first = accept(work, "Add synthetic memory files and document authority")
    source = (f'kind = "git"\ngit_dir = {json.dumps(str(bare))}\nbranch = "main"\n'
              'web_url = "https://gitea.example.org/fixture/knowledge"')
    include = ('documents = ["README.md", "docs"]\nmemory = ["memory"]\n'
               'document_metadata = "document-metadata.json"\n'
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

        assert state["capabilities"]["batch"] and state["capabilities"]["read"]
        help_result = cli(args.binary, port, "docs", "--help", token="not-authorized")
        assert help_result.returncode == 0 and b"--authority" in help_result.stdout
        version = subprocess.run([args.binary, "--version"], capture_output=True, timeout=2)
        assert version.returncode == 0 and b"gitea-brain-query" in version.stdout

        docs_args = ("docs", "fixtureapproval", "--path", "docs", "--authority", "current")
        matched_docs = query(args.binary, port, *docs_args)["result"]
        assert [(hit["path"], hit["authority"]) for hit in matched_docs] == [(authority_source, "current")]
        memory_args = ("memory", "checkpoint recovery", "--target", "system-0",
                       "--status", "active", "--since", "2026-01-02")
        matched_memory = query(args.binary, port, *memory_args)["result"]
        assert len(matched_memory) == 1
        assert matched_memory[0]["status"] == "active" and "system-0" in matched_memory[0]["targets"]
        excerpt = query(args.binary, port, "read", authority_source, "--at", first, "--lines", "3:3")
        assert excerpt["result"]["text"] == "Fixtureapproval is ready.\n", excerpt

        def failed_read(path, revision, lines, error):
            result = cli(args.binary, port, "read", path, "--at", revision, "--lines", lines)
            assert result.returncode and not result.stdout
            assert json.loads(result.stderr)["error"] == error, result

        for denied_path in ("memory/history.jsonl", "private/notes.md", "document-metadata.json",
                            "catalog/systems/system-0.yaml"):
            failed_read(denied_path, first, "1:1", "source_not_found")
        failed_read(authority_source, first, "99:100", "source_line_not_found")

        operations = [
            {"op": "docs", "query": "fixtureapproval", "path": "docs", "authority": "current"},
            {"op": "memory", "query": "checkpoint recovery", "target": "system-0", "status": "active",
             "since": "2026-01-02"},
            {"op": "target", "query": "system-0"},
            {"op": "read", "path": authority_source, "revision": first, "start_line": 3, "end_line": 3},
            {"op": "target", "query": "not-a-fixture-target"},
        ]
        mixed = cli(args.binary, port, "batch", "--stdin", payload=json.dumps({"requests": operations}).encode())
        assert mixed.returncode == 0, mixed.stderr
        batch = json.loads(mixed.stdout)
        assert batch["revision"] == first and not batch["stale"]
        assert [item["op"] for item in batch["result"]] == ["docs", "memory", "target", "read", "target"]
        assert batch["result"][0]["result"] == matched_docs
        assert batch["result"][1]["result"] == matched_memory
        assert batch["result"][2]["result"]["id"] == "system-0"
        assert batch["result"][3]["result"] == excerpt["result"]
        assert batch["result"][4] == {"op": "target", "error": "target_not_found", "http_status": 404}
        cached_requests = [operation for operation in operations if operation["op"] != "read"]
        cached = cli(args.binary, port, "batch", "--stdin", payload=json.dumps({"requests": cached_requests}).encode())
        assert cached.returncode == 0, cached.stderr
        expected = dict(batch, result=[item for item in batch["result"] if item["op"] != "read"])
        assert json.loads(cached.stdout) == expected

        branch = "agent/add-handoff"
        git("-C", work, "switch", "-c", branch)
        new_doc = work / "docs" / "new-handoff.md"
        new_doc.write_text("# Deployment handoff\n\nNewdocsig added via Git.\n")
        with ledger.open("a") as stream:
            stream.write(json.dumps({"id": "new-note", "summary": "Newpushsignature added via Git."}) + "\n")
        git("-C", work, "add", "docs/new-handoff.md", "memory/history.jsonl")
        git("-C", work, "commit", "-m", "Record deployment handoff")
        git("-C", work, "push", "-u", "fixture", "HEAD")

        pushed_at = int(time.time())

        def checked_after_push(client):
            code, status, _ = request(client, "/v1/status")
            return code == 200 and (status["last_checked_at"] or 0) > pushed_at

        wait_for(port, checked_after_push)
        for corpus, term in (("docs", "newdocsig"), ("memory", "newpushsignature")):
            before_merge = query(args.binary, port, corpus, term)
            assert before_merge["revision"] == first and not before_merge["result"], before_merge

        git("-C", work, "switch", "main")
        git("-C", work, "merge", "--no-ff", branch, "-m", "Merge deployment handoff")
        second = git("-C", work, "rev-parse", "HEAD").decode().strip()
        merge_started = time.perf_counter_ns()
        git("-C", work, "push", "fixture", "main")
        wait_for(port, lambda client: ready(client, second))

        published_doc = query(args.binary, port, "docs", "newdocsig")
        new = query(args.binary, port, "memory", "newpushsignature")
        visibility_ms = round((time.perf_counter_ns() - merge_started) / 1e6, 3)
        assert published_doc["revision"] == new["revision"] == second
        assert not published_doc["stale"] and not new["stale"]
        assert published_doc["result"][0]["url"].endswith(f"/commit/{second}/docs/new-handoff.md")
        assert new["result"][0]["line"] == args.memory_records + 1, new
        assert new["result"][0]["url"].endswith(
            f"/commit/{second}/memory/history.jsonl#L{args.memory_records + 1}"
        )
        waited = query(args.binary, port, "wait", "--revision", second, "--timeout", "1s")
        assert waited["revision"] == second and waited["ready"] and not waited["stale"]
        failed_read(authority_source, first, "1:1", "revision_mismatch")


        if not args.skip_recovery:
            verified_content = ledger.read_text()
            with ledger.open("a") as stream:
                stream.write("{bad-json\n")
            broken = accept(work, "Validate failure with malformed memory")
            def failed(client):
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
            "verified": (
                "auth, corpus isolation, commit/line provenance, branch push isolation, "
                "document and memory visibility after merge"
            ),
            "main_push_to_query_visibility_ms": visibility_ms,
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
        if args.p95_budget_ms is not None:
            over_budget = [
                corpus for corpus, metrics in result["cli"].items()
                if metrics["p95_ms"] > args.p95_budget_ms
            ]
            if over_budget:
                raise SystemExit(f"CLI p95 exceeds {args.p95_budget_ms:g} ms for: {', '.join(over_budget)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--docs", type=int, default=4600)
    parser.add_argument("--memory-records", type=int, default=4600)
    parser.add_argument("--samples", type=int, default=40)
    parser.add_argument("--p95-budget-ms", type=float, help="Fail if any CLI workload exceeds this p95")
    parser.add_argument("--skip-recovery", action="store_true")
    args = parser.parse_args()
    if args.docs < 2 or args.memory_records < 1 or args.samples < 0:
        parser.error("require at least two docs, one memory record and a nonnegative sample count")
    if args.p95_budget_ms is not None and (
        not math.isfinite(args.p95_budget_ms) or args.p95_budget_ms <= 0 or args.samples == 0
    ):
        parser.error("--p95-budget-ms requires a positive finite budget and at least one sample")
    with tempfile.TemporaryDirectory(prefix="brain-agent-workflow-", dir=args.scratch) as root:
        run(args, Path(root))


if __name__ == "__main__":
    main()
