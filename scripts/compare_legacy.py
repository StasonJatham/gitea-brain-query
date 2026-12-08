#!/usr/bin/env python3
"""Compare the unmodified Ops Brain client with warm Rust queries against one fixture."""

import argparse
import collections
import contextlib
import http.client
import json
import math
import os
from pathlib import Path
import random
import resource
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlsplit

from benchmark import BASE, GITEA_TOKEN, QUERY_TOKEN, accept, fixture, git, ready, request, service, wait_for

LEGACY_TOKEN = "benchmark-legacy-token"
LEGACY_SCRIPTS = ("ops-query", "ops_machine.py")


class FixtureGitea(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, revision, archive, routes, raw):
        super().__init__(("127.0.0.1", 0), Handler)
        self.revision = revision
        self.archive = archive
        self.routes = routes
        self.raw = raw
        self.totals = collections.Counter()
        self.lock = threading.Lock()

    def stats(self, client):
        with self.lock:
            return {key: value for (name, key), value in self.totals.items() if name == client}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        forge = self.server
        clients = {"token " + LEGACY_TOKEN: "legacy", "token " + GITEA_TOKEN: "rust"}
        client = clients.get(self.headers.get("Authorization"))
        parsed = urlsplit(self.path)
        query = parse_qs(parsed.query)
        raw_prefix = BASE + "/raw/"
        kind = None
        if client is None:
            code, data = 401, b""
        elif parsed.path == BASE + "/branches/main":
            kind, code = "branches", 200
            data = json.dumps({"commit": {"id": forge.revision}}).encode()
        elif parsed.path == BASE + f"/archive/{forge.revision}.tar.gz":
            kind, code = "archives", 200
            paths = tuple(sorted(query.get("path", ())))
            if len(paths) == 2 and paths == ("bin/ops-query", "knowledge/documents.json"):
                data = forge.routes["docs"]
            elif "ops" in paths and "bin" in paths:
                data = forge.routes["target"]
            elif paths:
                code, data = 422, b"unexpected archive path selection"
            else:
                data = forge.archive
        elif parsed.path.startswith(raw_prefix) and query.get("ref") == [forge.revision]:
            kind, code = "raw", 200
            data = forge.raw.get(unquote(parsed.path[len(raw_prefix):]))
            if data is None:
                code, data = 404, b""
        else:
            code, data = 404, b""
        if code == 200 and kind:
            with forge.lock:
                forge.totals[client, kind] += 1
                forge.totals[client, "response_payload_bytes"] += len(data)
        self.send_response(code)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            self.wfile.write(data)

    def log_message(self, *_):
        pass


def archive(bare, revision, *paths):
    return git("--git-dir", bare, "archive", "--format=tar.gz", "-1",
               "--prefix=knowledge/", revision, "--", *paths)


def make_fixture(args, root):
    work, bare, _ = fixture(root, args.docs, 0)
    ops = work / "ops"
    ops.mkdir()
    (work / "catalog").rename(ops / "catalog")
    (work / "docs").rename(ops / "docs")
    (work / "bin").mkdir()
    (work / "knowledge").mkdir()
    (ops / "evidence").mkdir()

    for script in LEGACY_SCRIPTS:
        content = git("-C", args.legacy_repo, "show", f"{args.legacy_revision}:bin/{script}")
        (work / "bin" / script).write_bytes(content)
    for folder, kind in (("systems", "System"), ("access", "Access")):
        for record in (ops / "catalog" / folder).glob("*.yaml"):
            record.write_text(f"kind: {kind}\n" + record.read_text())
    (ops / "catalog" / "procedures").mkdir()
    (ops / "catalog" / "procedures" / "sample.yaml").write_text(
        "kind: Procedure\nmetadata: {id: check-service, name: Check service}\n"
        "spec: {targets: [system-0], steps: [Check the service status]}\n"
    )
    documents = [
        {"path": f"ops/docs/guide-{number:05d}.md",
         "title": f"Recovery guide {number} lookupkey{number:05d}", "authority": "canonical"}
        for number in range(args.docs)
    ]
    doc_index = work / "knowledge/documents.json"
    doc_index.write_text(json.dumps({"documents": documents}, indent=2))
    rng = random.Random(755)
    with (ops / "evidence" / "large.bin").open("wb") as file:
        for _ in range(args.archive_mib):
            file.write(rng.randbytes(1024**2))
        for _ in range(args.expand_mib):
            file.write(bytes(1024**2))

    revision = accept(work, "Synthetic Ops Brain fixture")
    routes = {
        "target": archive(bare, revision, "bin", "ops", "knowledge/documents.json"),
        "docs": archive(bare, revision, "bin/ops-query", "knowledge/documents.json"),
    }
    raw_path = documents[0]["path"]
    raw = {raw_path: (work / raw_path).read_bytes()}
    return revision, archive(bare, revision), routes, raw, raw_path, sum(
        file.stat().st_size for file in ops.rglob("*") if file.is_file()
    )


LEGACY_RUNNER = """
import os
import runpy
import sys
module, base_url, *args = sys.argv[1:]
main = runpy.run_path(module)["main"]
main.__globals__.update(API=base_url + "/api/v1/repos/example/knowledge", URL=base_url,
                        client_token=lambda: os.environ["FIXTURE_LEGACY_TOKEN"])
sys.argv = ["ops-brain", *args]
raise SystemExit(main())
"""


def average_stats(timings):
    timings = sorted(timings)
    return {
        label: round(timings[math.ceil(len(timings) * pos) - 1], 3)
        for label, pos in (("p50_ms", 0.5), ("p95_ms", 0.95), ("p99_ms", 0.99), ("max_ms", 1))
    }


def children_cpu():
    r = resource.getrusage(resource.RUSAGE_CHILDREN)
    return r.ru_utime + r.ru_stime


def time_calls(times, action, validate):
    data_sizes = []
    elapsed = []
    cpu_start = children_cpu()
    for sample in range(times):
        started = time.perf_counter_ns()
        value, byte_count = action(sample)
        elapsed.append((time.perf_counter_ns() - started) / 1e6)
        validate(sample, value)
        data_sizes.append(byte_count)
    return {
        "samples": times, **average_stats(elapsed),
        "mean_reply_bytes": round(sum(data_sizes) / len(data_sizes), 1),
        "client_subprocess_cpu_ms_per_call": round((children_cpu() - cpu_start) * 1000 / times, 3),
    }


def observed(forge, client, action):
    before = forge.stats(client)
    result = action()
    after = forge.stats(client)
    result["gitea_requests"] = {
        key: after.get(key, 0) - before.get(key, 0) for key in ("branches", "archives", "raw")
    }
    result["gitea_payload_bytes_per_call"] = round(
        (after.get("response_payload_bytes", 0) - before.get("response_payload_bytes", 0)) / result["samples"], 1
    )
    return result


def compare(args, root):
    revision, upstream_archive, routes, raw, raw_path, ops_bytes = make_fixture(args, root)
    forge = FixtureGitea(revision, upstream_archive, routes, raw)
    worker = threading.Thread(target=forge.serve_forever, daemon=True)
    worker.start()
    base_url = f"http://127.0.0.1:{forge.server_port}/forge"
    source = (f'kind = "gitea"\nurl = "{base_url}"\nowner = "example"\nrepo = "knowledge"\n'
              'branch = "main"\ntoken_env = "BRAIN_GITEA_TOKEN"')
    include = ('documents = ["ops/docs", "README.md"]\n'
               'systems = "ops/catalog/systems"\naccess = "ops/catalog/access"\n')
    env = dict(os.environ, FIXTURE_LEGACY_TOKEN=LEGACY_TOKEN, PYTHONDONTWRITEBYTECODE="1", TMPDIR=str(root))
    result = {
        "fixture_revision": revision,
        "legacy_scripts_revision": args.legacy_revision,
        "fixture_documents": args.docs, "fixture_systems": 160,
        "uncompressed_ops_bytes": ops_bytes,
    }

    def legacy(argv, parse=True):
        payload = subprocess.check_output(
            [sys.executable, "-B", "-c", LEGACY_RUNNER, args.legacy_client, base_url, *argv], env=env,
        )
        return json.loads(payload) if parse else payload, len(payload)

    def validate_read(_, result):
        assert result == raw[raw_path]

    def validate_legacy_target(sample, result):
        assert result["system"]["id"] == target_id(sample), result
        assert result["brain_revision"] == revision and result["access"][0]["method"] == "ssh", result

    def validate_rust_target(sample, result):
        assert result["result"]["id"] == target_id(sample), result
        assert result["revision"] == revision and result["result"]["access"][0]["method"] == "ssh", result

    def validate_doc(sample, result, old):
        rows = result["items" if old else "result"]
        assert rows[0]["path"] == f"ops/docs/guide-{sample % args.docs:05d}.md", result
        assert result["brain_revision" if old else "revision"] == revision, result

    def target_id(sample):
        return f"system-{sample % 160}"

    def doc_term(sample):
        return f"lookupkey{sample % args.docs:05d}"

    try:
        # Exercise the normal launcher code with a fake origin and token. It still
        # fetches, extracts, runs the accepted command and deletes the workspace.
        validate_legacy_target(0, legacy(["query", "target", "system-0", "--compact"])[0])
        validate_doc(0, legacy(["query", "docs", doc_term(0), "--limit", "5"])[0], True)
        result["legacy_target"] = observed(forge, "legacy", lambda: time_calls(
            args.samples, lambda i: legacy(["query", "target", target_id(i), "--compact"]), validate_legacy_target,
        ))
        result["legacy_docs"] = observed(forge, "legacy", lambda: time_calls(
            args.samples, lambda i: legacy(["query", "docs", doc_term(i), "--limit", "5"]),
            lambda i, value: validate_doc(i, value, True),
        ))
        result["legacy_raw_read"] = observed(forge, "legacy", lambda: time_calls(
            args.samples, lambda _: legacy(["read", raw_path], parse=False), validate_read,
        ))

        startup = time.monotonic()
        with service(args.binary, root / "rust", source, "", include=include, refresh_seconds=30) as (port, _):
            wait_for(port, lambda client: ready(client, revision))
            result["rust_initial_index"] = {
                "startup_to_ready_ms": round((time.monotonic() - startup) * 1000, 1),
                "gitea_resources": forge.stats("rust"),
                "sqlite_bytes": (root / "rust" / "index.sqlite3").stat().st_size,
            }
            def curl(path, body):
                payload = subprocess.check_output(
                    ["curl", "-q", "-fsS", "--noproxy", "*", "--max-time", "5",
                     "-H", f"Authorization: Bearer {QUERY_TOKEN}", "-H", "Content-Type: application/json",
                     "--data-binary", json.dumps(body), f"http://127.0.0.1:{port}{path}"],
                )
                return json.loads(payload), len(payload)

            result["rust_target_cli"] = observed(forge, "rust", lambda: time_calls(
                args.samples, lambda i: curl("/v1/target", {"query": target_id(i)}), validate_rust_target,
            ))
            result["rust_docs_cli"] = observed(forge, "rust", lambda: time_calls(
                args.samples, lambda i: curl("/v1/docs", {"query": doc_term(i), "limit": 5}),
                lambda i, value: validate_doc(i, value, False),
            ))
            client = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            try:
                def rust(path, body):
                    code, response, size = request(client, path, body)
                    assert code == 200, (code, response)
                    return response, size

                result["rust_target_http"] = observed(forge, "rust", lambda: time_calls(
                    args.samples, lambda i: rust("/v1/target", {"query": target_id(i)}), validate_rust_target,
                ))
                result["rust_docs_http"] = observed(forge, "rust", lambda: time_calls(
                    args.samples, lambda i: rust("/v1/docs", {"query": doc_term(args.samples + i), "limit": 5}),
                    lambda i, value: validate_doc(args.samples + i, value, False),
                ))
            finally:
                client.close()
    finally:
        forge.shutdown()
        forge.server_close()
        worker.join()
    for name in ("target", "docs"):
        assert result[f"legacy_{name}"]["gitea_requests"] == {
            "branches": args.samples, "archives": args.samples, "raw": 0,
        }
        for transport in ("cli", "http"):
            assert result[f"rust_{name}_{transport}"]["gitea_requests"]["archives"] == 0
    assert result["legacy_raw_read"]["gitea_requests"] == {
        "branches": args.samples, "archives": 0, "raw": args.samples,
    }
    assert forge.stats("rust")["archives"] == 1
    print(json.dumps(result, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--legacy-client", type=lambda p: Path(p).resolve(), required=True,
                        help="path to the installed ops_brain.py module")
    parser.add_argument("--legacy-repo", type=lambda p: Path(p).resolve(), required=True,
                        help="approved checkout of the legacy Ops Brain Git repository")
    parser.add_argument("--legacy-revision", required=True, help="accepted Ops Brain commit to use for query code")
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--docs", type=int, default=4600)
    parser.add_argument("--archive-mib", type=int, default=24)
    parser.add_argument("--expand-mib", type=int, default=68)
    args = parser.parse_args()
    if args.docs < 160 or args.samples < 1 or min(args.archive_mib, args.expand_mib) < 0:
        parser.error("require at least 160 docs, one sample, and nonnegative archive sizes")
    with tempfile.TemporaryDirectory(prefix="brain-legacy-compare-", dir=args.scratch) as root:
        compare(args, Path(root))


if __name__ == "__main__":
    main()
