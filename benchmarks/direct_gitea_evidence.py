#!/usr/bin/env python3
"""Retrieve workflow evidence with the Gitea branch and raw file APIs."""

import http.client
import json
import os
import sys
from urllib.parse import quote, urlsplit

import yaml


def retrieve(url, repository, branch, scenario, tokenizer=None):
    endpoint = urlsplit(url)
    if endpoint.scheme != "https" and not (
        endpoint.scheme == "http" and endpoint.hostname in {"localhost", "127.0.0.1", "::1"}
    ):
        raise ValueError("Direct Gitea retrieval requires HTTPS or loopback HTTP")
    connection_type = (
        http.client.HTTPSConnection if endpoint.scheme == "https" else http.client.HTTPConnection
    )
    base = f"{endpoint.path.rstrip('/')}/api/v1/repos/{repository}"
    headers = {"Authorization": f"token {os.environ['BENCHMARK_GITEA_TOKEN']}"}
    client = connection_type(endpoint.hostname, endpoint.port, timeout=10)
    response_bytes = 0
    response_tokens = 0

    def fetch(path):
        nonlocal response_bytes, response_tokens
        client.request("GET", base + path, headers=headers)
        reply = client.getresponse()
        if reply.status != 200:
            raise RuntimeError(f"Gitea returned HTTP {reply.status}")
        body = reply.read()
        response_bytes += len(body)
        if tokenizer is not None:
            response_tokens += len(tokenizer.encode_ordinary(body.decode()))
        return body

    try:
        revision = json.loads(fetch(f"/branches/{quote(branch, safe='')}"))["commit"]["id"]

        def raw(path):
            return fetch(f"/raw/{quote(path, safe='/')}?ref={quote(revision, safe='')}")

        docs, memory, target = (scenario[key] for key in ("docs", "memory", "target"))
        doc_lines = raw(docs["path"]).decode().splitlines()
        title = next(line.removeprefix("# ").strip() for line in doc_lines if line.startswith("# "))
        doc_excerpt = next(found for line in doc_lines if (found := line.partition(docs["excerpt"])[1]))
        memory_lines = raw(memory["path"]).splitlines()
        memory_body = json.loads(memory_lines[memory["line"] - 1])[memory.get("field", "summary")]
        if memory["excerpt"] not in memory_body:
            raise RuntimeError("Raw memory evidence differs")
        metadata = yaml.safe_load(raw(target["path"]))["metadata"]
        access = yaml.safe_load(raw(target["access_path"]))["spec"]
        if access["target"] != metadata["id"]:
            raise RuntimeError("Raw access record differs")
    finally:
        client.close()

    return {
        "revision": revision,
        "docs": {"path": docs["path"], "title": title, "excerpt": doc_excerpt},
        "memory": {"path": memory["path"], "line": memory["line"], "excerpt": memory["excerpt"]},
        "target": {
            "id": metadata["id"], "name": metadata["name"], "status": metadata["status"],
            "path": target["path"], "access_path": target["access_path"], "access_method": access["method"],
        },
    }, response_bytes, response_tokens


if __name__ == "__main__":
    try:
        encoding = None
        if len(sys.argv) > 4:
            import tiktoken

            encoding = tiktoken.get_encoding(sys.argv[4])
        result, response_bytes, response_tokens = retrieve(
            sys.argv[1], sys.argv[2], sys.argv[3], json.load(sys.stdin), encoding
        )
    except Exception:
        sys.exit("Direct Gitea retrieval or evidence validation failed.")
    if encoding is None:
        print(json.dumps(result, separators=(",", ":")))
        print(f"response_body_bytes={response_bytes}", file=sys.stderr)
    else:
        print(json.dumps({"response_body_tokens": response_tokens, "revision": result["revision"]}))
