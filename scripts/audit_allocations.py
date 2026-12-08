#!/usr/bin/env python3
"""Compare macOS process malloc events for warmed public-corpus queries."""

import argparse
import http.client
import json
from pathlib import Path
import shlex
import subprocess
import tempfile

from benchmark import git, ready, request, service, wait_for

TERMS = ("ownership", "lifetime", "borrowing", "trait", "iterator")


def allocations(pid):
    with subprocess.Popen(
        ["malloc_history", str(pid), "-allEvents"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    ) as process:
        count = sum(line.startswith("ALLOC ") for line in process.stdout)
        error = process.stderr.read()
        if process.wait() or not count:
            raise RuntimeError(f"unable to read malloc history: {error}")
        return count


def measure(binary, root, label, repository, revision, calls):
    logs = root / "logs"
    logs.mkdir(exist_ok=True)
    wrapper = root / f"{label}-wrapper"
    wrapper.write_text(
        "#!/bin/sh\n"
        f"export MallocStackLoggingDirectory={shlex.quote(str(logs))}\n"
        "export MallocStackLoggingNoCompact=1\n"
        f"exec {shlex.quote(str(binary))} \"$@\"\n"
    )
    wrapper.chmod(0o700)
    source = f'kind = "git"\ngit_dir = {json.dumps(str(repository))}\nbranch = "main"'
    with service(wrapper, root / label, source, "", include='documents = ["src"]\n',
                 refresh_seconds=30) as (port, pid):
        wait_for(port, lambda client: ready(client, revision))
        client = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        try:
            for term in TERMS:
                assert request(client, "/v1/docs", {"query": term})[0] == 200
            before = allocations(pid)
            for i in range(calls):
                assert request(client, "/v1/docs", {"query": TERMS[i % len(TERMS)]})[0] == 200
            return allocations(pid) - before
        finally:
            client.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--binary", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--book", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--scratch", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--calls", type=int, default=500)
    args = parser.parse_args()
    if args.calls < 1:
        parser.error("--calls must be positive")
    revision = git("--git-dir", args.book, "rev-parse", "refs/heads/main").decode().strip()
    with tempfile.TemporaryDirectory(prefix="brain-allocations-", dir=args.scratch) as root:
        before = measure(args.baseline, Path(root), "baseline", args.book, revision, args.calls)
        after = measure(args.binary, Path(root), "candidate", args.book, revision, args.calls)
    print(json.dumps({"calls": args.calls, "baseline_malloc_events": before,
                      "candidate_malloc_events": after, "book_revision": revision}, indent=2))


if __name__ == "__main__":
    main()
