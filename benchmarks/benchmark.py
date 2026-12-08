#!/usr/bin/env python3
"""Exercise both sources and measure HTTP latency with a disposable repository."""

import argparse
import concurrent.futures
import contextlib
import gzip
import http.client
import json
import math
import os
from pathlib import Path
import random
import re
import socket
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

QUERY_TOKEN = "benchmark-query-token"
GITEA_TOKEN = "benchmark-upstream-token"
BASE = "/forge/api/v1/repos/example/knowledge"


def git(*args):
    return subprocess.check_output(
        ["git", "-c", "core.hooksPath=/dev/null", "-c", "user.name=Benchmark",
         "-c", "user.email=benchmark@example.invalid", *map(str, args)],
        stderr=subprocess.DEVNULL,
    )


def fixture(root, count, excluded_mib):
    work = root / "work"
    bare = root / "knowledge.git"
    git("init", "--initial-branch=main", work)
    git("init", "--bare", "--initial-branch=main", bare)
    for folder in ("docs", "catalog/systems", "catalog/access", "private"):
        (work / folder).mkdir(parents=True)
    words = ("cluster service dashboard database recovery operations node runbook "
             "guide status startup health reports index storage maintenance "
             "scheduler alerts incident repair checks agent metadata").split()
    rng = random.Random(4655)
    for num in range(count):
        body = " ".join(rng.choices(words, k=720))
        (work / "docs" / f"guide-{num:05d}.md").write_text(
            f"# Recovery guide {num}\n\nlookupkey{num:05d} {body}\n"
        )
    for num in range(min(count, 160)):
        aliases = f"[service-{num}, shared]" if num < 2 else f"[service-{num}]"
        (work / "catalog/systems" / f"system-{num}.yaml").write_text(
            f"metadata: {{id: system-{num}, name: Service {num}, status: active}}\n"
            f"spec: {{type: service, namespace: example, aliases: {aliases}}}\n"
        )
        (work / "catalog/access" / f"access-{num}.yaml").write_text(
            f"spec: {{target: system-{num}, method: ssh, private_note: neverinclude}}\n"
        )
    (work / "private" / "notes.md").write_text("# neverinclude\n")
    (work / "README.md").write_text("# Knowledge fixture\n")
    if excluded_mib:
        (work / "private" / "asset.bin").write_bytes(rng.randbytes(excluded_mib * 1024**2))
    git("-C", work, "remote", "add", "fixture", bare)
    return work, bare, accept(work, "First fixture")


def accept(work, message):
    git("-C", work, "add", "--all")
    git("-C", work, "commit", "-m", message)
    git("-C", work, "push", "fixture", "main")
    return git("-C", work, "rev-parse", "HEAD").decode().strip()


def tarball(bare, revision):
    return gzip.compress(git("--git-dir", bare, "archive", "--prefix=knowledge/", revision), compresslevel=1)


class Forge(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        import sys
        if not isinstance(sys.exc_info()[1], (BrokenPipeError, ConnectionResetError)):
            super().handle_error(request, client_address)

    def __init__(self, revision, archive):
        super().__init__(("127.0.0.1", 0), Handler)
        self.revision = revision
        self.archive = archive
        self.branch_requests = 0
        self.archive_requests = 0
        self.archive_bytes = 0
        self.offline = False


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        forge = self.server
        if self.headers.get("Authorization") != "token " + GITEA_TOKEN:
            code, payload = 401, b""
        elif forge.offline:
            code, payload = 503, b""
        elif self.path == BASE + "/branches/main":
            forge.branch_requests += 1
            code, payload = 200, json.dumps({"commit": {"id": forge.revision}}).encode()
        elif self.path == BASE + f"/archive/{forge.revision}.tar.gz":
            forge.archive_requests += 1
            code, payload = 200, forge.archive
            forge.archive_bytes += len(payload)
        else:
            code, payload = 404, b""
        self.send_response(code)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            self.wfile.write(payload)

    def log_message(self, *_):
        pass


def request(client, path, body=None, token=QUERY_TOKEN):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    client.request("GET" if body is None else "POST", path,
                   None if body is None else json.dumps(body), headers)
    response = client.getresponse()
    content = response.read()
    return response.status, json.loads(content) if content else None, len(content)


def wait_for(port, check):
    limit = time.monotonic() + 30
    while time.monotonic() < limit:
        client = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
        try:
            if check(client):
                return
        except (ConnectionError, TimeoutError):
            pass
        finally:
            client.close()
        time.sleep(0.01)
    raise RuntimeError("service state did not converge")


@contextlib.contextmanager
def service(binary, folder, source, settings, include=None, refresh_seconds=1):
    if include is None:
        include = (
            'documents = ["docs", "README.md", "optional-missing"]\n'
            'systems = "catalog/systems"\naccess = "catalog/access"\n'
        )
    folder.mkdir(exist_ok=True)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    config = folder / "config.toml"
    config.write_text(
        f'bind = "127.0.0.1:{port}"\nindex = {json.dumps(str(folder / "index.sqlite3"))}\n'
        f'refresh_seconds = {refresh_seconds}\nrequest_timeout_seconds = 5\n'
        + settings + '\n[source]\n' + source + '\n[include]\n' + include
    )
    env = dict(os.environ, BRAIN_QUERY_TOKEN=QUERY_TOKEN, BRAIN_GITEA_TOKEN=GITEA_TOKEN)
    with (folder / "service.log").open("w+") as log:
        proc = subprocess.Popen([binary, config], env=env, stdout=log, stderr=log)
        try:
            wait_for(port, lambda client: request(client, "/livez")[0] == 204)
            assert request_once(port, "/v1/status", token=None)[0] == 401
            yield port, proc.pid
        except Exception:
            log.seek(0)
            print(log.read())
            raise
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def request_once(port, path, body=None, token=QUERY_TOKEN):
    client = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
    try:
        return request(client, path, body, token)
    finally:
        client.close()


def query(port, path, body):
    status, data, _ = request_once(port, path, body)
    assert status == 200, (status, data)
    return data


def verify(port, revision):
    state = query(port, "/v1/status", None)
    assert state["revision"] == revision and not state["stale"], state
    exact = query(port, "/v1/target", {"query": "system-0"})
    alias = query(port, "/v1/target", {"query": "Service 0"})
    assert exact == alias and exact["result"]["access"][0]["method"] == "ssh", exact
    assert "neverinclude" not in str(exact), exact
    assert request_once(port, "/v1/target", {"query": "shared"})[0] == 409
    assert request_once(port, "/v1/target", {"query": "unknown"})[0] == 404
    doc = query(port, "/v1/docs", {"query": "lookupkey00000", "limit": 1})
    assert doc["result"][0]["path"] == "docs/guide-00000.md", doc
    assert f"/src/commit/{revision}/docs/" in doc["result"][0]["url"], doc
    assert query(port, "/v1/docs", {"query": "neverinclude"})["result"] == []
    assert request_once(port, "/v1/docs", {"query": "x", "limit": 21})[0] == 400
    assert request_once(port, "/v1/docs", {"query": 'x" OR *'})[0] == 200
    return exact["result"], doc["result"]


def measure(port, requests, concurrency, kind, doc_count):
    def worker(worker_id):
        client = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
        timings = []
        sizes = []
        try:
            for number in range(worker_id, requests, concurrency):
                if kind == "target" or (kind == "mixed" and number % 2 == 0):
                    path = "/v1/target"
                    body = {"query": f"system-{number % min(160, doc_count)}"}
                else:
                    path = "/v1/docs"
                    if kind == "broad_distinct":
                        terms = ("cluster", "service", "dashboard", "database", "recovery",
                                 "operations", "node", "runbook", "guide", "status", "storage",
                                 "startup", "health", "reports", "index", "maintenance")
                        left = number % len(terms)
                        right = (left + 1 + number // len(terms) % (len(terms) - 1)) % len(terms)
                        query_text = f"{terms[left]} {terms[right]}"
                    elif kind in {"broad", "mixed"}:
                        query_text = "cluster service"
                    else:
                        query_text = f"lookupkey{number % doc_count:05d}"
                    body = {"query": query_text, "limit": 5}
                start = time.perf_counter_ns()
                status, payload, size = request(client, path, body)
                elapsed = (time.perf_counter_ns() - start) / 1e6
                assert status == 200 and payload["result"], (kind, status, payload)
                timings.append(elapsed)
                sizes.append(size)
        finally:
            client.close()
        return timings, sizes

    started = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(concurrency) as pool:
        results = list(pool.map(worker, range(concurrency)))
    elapsed = time.monotonic() - started
    timings = sorted(time for result, _ in results for time in result)
    sizes = [size for _, result in results for size in result]
    return {
        "workload": kind, "clients": concurrency, "requests": requests,
        **{f"p{p}_ms": round(timings[math.ceil(len(timings) * p / 100) - 1], 3) for p in (50, 95, 99)},
        "max_ms": round(timings[-1], 3), "requests_per_second": round(requests / elapsed),
        "mean_response_bytes": round(sum(sizes) / len(sizes)),
    }


def ready(client, revision):
    code, state, _ = request(client, "/v1/status")
    return code == 200 and state["revision"] == revision and not state["stale"]


def rss_mib(pid):
    return round(int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)])) / 1024, 1)


def run(args, root):
    work, bare, revision = fixture(root, args.docs, args.excluded_mib)
    forge = Forge(revision, tarball(bare, revision))
    threading.Thread(target=forge.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{forge.server_port}/forge"
    git_src = f'kind = "git"\ngit_dir = {json.dumps(str(bare))}\nbranch = "main"\nweb_url = "{url}/example/knowledge"'
    api_src = f'kind = "gitea"\nurl = "{url}"\nowner = "example"\nrepo = "knowledge"\nbranch = "main"\ntoken_env = "BRAIN_GITEA_TOKEN"'
    results = {"documents": args.docs + 1, "excluded_mib": args.excluded_mib, "modes": {}}
    try:
        with contextlib.ExitStack() as stack:
            sources = {"git": git_src, "gitea": api_src}
            running = {}
            fixture_results = []
            for name, source in sources.items():
                started = time.monotonic()
                folder = root / name
                port, pid = stack.enter_context(service(args.binary, folder, source, args.settings))
                wait_for(port, lambda client: ready(client, revision))
                cold_ms = round((time.monotonic() - started) * 1000, 1)
                running[name] = port
                fixture_results.append(verify(port, revision))
                db = folder / "index.sqlite3"
                matched = re.search(r"in ([0-9.]+)s", (folder / "service.log").read_text())
                results["modes"][name] = {
                    "start_to_ready_ms": cold_ms, "db_mib": round(db.stat().st_size / 1024**2, 2),
                    "archive_download_bytes": forge.archive_bytes if name == "gitea" else 0,
                    "worker_refresh_ms": round(float(matched.group(1)) * 1000) if matched else None,
                }
                if args.requests:
                    results["modes"][name]["latency"] = [
                        measure(port, args.requests, concurrency, kind, args.docs)
                        for concurrency, kind in [(1, "target"), (1, "narrow"), (1, "broad"),
                                                  (args.clients, "target"), (args.clients, "narrow"),
                                                  (args.clients, "broad"), (args.clients, "mixed")]
                    ]
                results["modes"][name]["active_rss_mib"] = rss_mib(pid)
            assert fixture_results[0] == fixture_results[1], fixture_results
            branch_poll_count = forge.branch_requests
            wait_for(running["gitea"], lambda _: forge.branch_requests > branch_poll_count)
            assert forge.archive_requests == 1, forge.archive_requests
            assert len(re.findall(r"^indexed ", (root / "git/service.log").read_text(), re.M)) == 1

            bad = work / "catalog/systems/system-0.yaml"
            original = bad.read_text()
            bad.write_text("metadata: [")
            broken = accept(work, "Malformed catalog update")
            forge.revision, forge.archive = broken, tarball(bare, broken)[:-10]
            def failed(client):
                _, state, _ = request(client, "/v1/status")
                return state["refresh_failed"] and state["upstream_revision"] == broken
            for port in running.values():
                wait_for(port, failed)
                old = query(port, "/v1/target", {"query": "system-0"})
                assert old["revision"] == revision and old["stale"], old

            bad.write_text(original)
            (work / "docs/guide-00000.md").unlink()
            (work / "docs/update.md").write_text("# Updated revision\nbrandnewkeyword")
            new = accept(work, "Replace one document")
            forge.revision, forge.archive = new, tarball(bare, new)
            for port in running.values():
                wait_for(port, lambda client: ready(client, new))
                assert query(port, "/v1/docs", {"query": "lookupkey00000"})["result"] == []
                assert query(port, "/v1/docs", {"query": "brandnewkeyword"})["result"][0]["path"] == "docs/update.md"

        forge.offline = True
        with service(args.binary, root / "gitea", api_src, args.settings) as (port, _):
            cached = query(port, "/v1/target", {"query": "system-0"})
            assert cached["stale"] and cached["revision"] == new, cached
        db = root / "gitea/index.sqlite3"
        stale_time = time.time() - 10
        os.utime(db, (stale_time, stale_time))
        abandoned = db.with_name(".index.sqlite3-stage-abandoned")
        abandoned.touch()
        expiry = "max_stale_seconds = 1\n" + args.settings
        with service(args.binary, root / "gitea", api_src, expiry) as (port, _):
            assert request_once(port, "/readyz")[0] == 503
            assert request_once(port, "/v1/target", {"query": "system-0"})[0] == 503
            wait_for(port, lambda _: not db.exists())
            assert not abandoned.exists()
            forge.offline = False
            wait_for(port, lambda client: ready(client, new))
        forge.offline = True
        with service(args.binary, root / "unavailable", api_src, args.settings) as (port, _):
            assert request_once(port, "/readyz")[0] == 503
            assert request_once(port, "/v1/target", {"query": "system-0"})[0] == 503
    finally:
        forge.shutdown()
        forge.server_close()

    results["verification"] = "passed: API auth, source parity, no reindex on unchanged revision, stale fallback, commit refresh and deletion, offline restart, stale snapshot purge and recovery, abandoned staging cleanup, empty-index readiness"
    print(json.dumps(results, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda value: Path(value).resolve(), required=True)
    parser.add_argument("--scratch", type=Path, required=True, help="directory for disposable repos and indexes")
    parser.add_argument("--docs", type=int, default=4600)
    parser.add_argument("--excluded-mib", type=int, default=24)
    parser.add_argument("--requests", type=int, default=300, help="requests per workload, 0 to verify only")
    parser.add_argument("--clients", type=int, default=16)
    parser.add_argument("--settings", default="", help="additional top-level TOML for tuning comparisons")
    args = parser.parse_args()
    if args.docs < 2 or args.requests < 0 or args.clients < 1:
        parser.error("require at least two docs, at least one client, and nonnegative request count")
    with tempfile.TemporaryDirectory(prefix="brain-benchmark-", dir=args.scratch) as root:
        run(args, Path(root))


if __name__ == "__main__":
    main()
