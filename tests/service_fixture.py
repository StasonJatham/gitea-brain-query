"""Disposable Git repositories and loopback services shared by tests and benchmarks."""

import contextlib
import gzip
import http.client
import json
import os
import random
import socket
import subprocess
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


def ready(client, revision):
    code, state, _ = request(client, "/v1/status")
    return code == 200 and state["revision"] == revision and not state["stale"]
