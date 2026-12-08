#!/usr/bin/env python3
"""Measure an authenticated query service using private, revision-pinned workloads."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import resource
import subprocess
import sys
import time
from urllib.parse import urlsplit


def percentiles(values):
    ordered = sorted(values)
    return {f"p{p}_ms": round(ordered[math.ceil(len(ordered) * p / 100) - 1], 3)
            for p in (50, 95, 99)}


def counters(pid):
    root = Path(f"/proc/{pid}")
    fields = (root / "stat").read_text().rsplit(")", 1)[1].split()
    fs = dict(line.split(": ") for line in (root / "io").read_text().splitlines())
    cpu = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    return cpu, int(fs["syscr"]), int(fs["read_bytes"])


def peak_rss(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmHWM:"):
            return round(int(line.split()[1]) / 1024, 3)
    raise RuntimeError("could not measure service RSS")


def connection(url):
    scheme = urlsplit(url)
    if scheme.path not in {"", "/"} or scheme.query or scheme.fragment or scheme.username is not None:
        raise ValueError("benchmark URL must be a service origin")
    if scheme.scheme == "https":
        return http.client.HTTPSConnection(scheme.hostname, scheme.port, timeout=10)
    if scheme.scheme == "http" and scheme.hostname in {"localhost", "127.0.0.1", "::1"}:
        return http.client.HTTPConnection(scheme.hostname, scheme.port, timeout=10)
    raise ValueError("benchmark requests require HTTPS or loopback HTTP")


def request(client, endpoint, payload, headers):
    client.request("POST" if payload is not None else "GET", "/v1/" + endpoint, payload, headers)
    response = client.getresponse()
    body = response.read()
    if response.status != 200:
        raise RuntimeError(f"query service returned HTTP {response.status}")
    return body


def verify(body, revision):
    data = json.loads(body)
    if data.get("revision") != revision or data.get("stale") is not False:
        raise RuntimeError("query returned a different or stale revision")
    return data


def measure(args, groups, headers, revision):
    reference = {}
    with closing(connection(args.url)) as client:
        for group, cases in groups.items():
            outputs = []
            for endpoint, body in cases:
                value = verify(request(client, endpoint, body, headers), revision)
                outputs.append(hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest())
            reference[group] = outputs

    def worker(cases, count, lane, workers):
        with closing(connection(args.url)) as client:
            result = []
            for i in range(lane, count, workers):
                index = i % len(cases)
                endpoint, body = cases[index]
                now = time.perf_counter_ns()
                reply = request(client, endpoint, body, headers)
                elapsed = (time.perf_counter_ns() - now) / 1e6
                result.append((index, elapsed, reply))
            return result

    output = {}
    for group, cases in groups.items():
        output[group] = {}
        for workers in args.clients:
            before = counters(args.pid)
            started = time.monotonic()
            with ThreadPoolExecutor(max_workers=workers) as pool:
                jobs = [pool.submit(worker, cases, args.samples, lane, workers) for lane in range(workers)]
                batch = [entry for job in jobs for entry in job.result()]
            elapsed = time.monotonic() - started
            after = counters(args.pid)
            for i, _, body in batch:
                value = verify(body, revision)
                digest = hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()
                if digest != reference[group][i]:
                    raise RuntimeError("query evidence changed during the timed run")
            output[group][str(workers)] = {
                **percentiles([item[1] for item in batch]),
                "requests_per_second": round(len(batch) / elapsed, 1),
                "service_cpu_ms_per_request": round((after[0] - before[0]) * 1000 / len(batch), 4),
                "read_syscalls_per_request": round((after[1] - before[1]) / len(batch), 3),
                "physical_read_bytes": after[2] - before[2],
                "mean_response_bytes": round(sum(len(item[2]) for item in batch) / len(batch), 1),
            }
    return output, reference


def child_cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def measure_cli(args, cases, revision):
    env = dict(os.environ, BRAIN_QUERY_URL=args.url, BRAIN_QUERY_TIMEOUT_MS="10000")
    values = []
    sample_bytes = 0
    before = child_cpu()
    for number in range(args.cli_samples):
        case = cases[number % len(cases)]
        payload = json.dumps(case["input"]).encode() if "input" in case else None
        started = time.perf_counter_ns()
        result = subprocess.run([args.binary, "query", *case["args"]], input=payload, env=env,
                                capture_output=True, check=True, timeout=12)
        values.append((time.perf_counter_ns() - started) / 1e6)
        sample_bytes += len(result.stdout)
        verify(result.stdout, revision)
    return {**percentiles(values), "mean_client_cpu_ms": round((child_cpu() - before) * 1000 / len(values), 3),
            "queries_per_second": round(len(values) * 1000 / sum(values), 1),
            "mean_stdout_bytes": round(sample_bytes / len(values), 1)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--scenarios", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=400)
    parser.add_argument("--clients", type=int, nargs="+", default=[1, 4])
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--cli-samples", type=int, default=100)
    parser.add_argument("--fingerprints", type=Path, help="write private evidence fingerprints for comparison")
    parser.add_argument("--expect-fingerprints", type=Path, help="verify against fingerprints from a baseline run")
    args = parser.parse_args()
    if args.samples < 1 or min(args.clients) < 1 or args.cli_samples < 1:
        parser.error("sample and client counts must be positive")
    token = os.environ.get("BRAIN_QUERY_TOKEN")
    if not token:
        parser.error("set BRAIN_QUERY_TOKEN")
    plan = json.loads(args.scenarios.read_text())
    groups = {name: [(item["op"], json.dumps(item["body"]).encode()) for item in cases]
              for name, cases in plan["http"].items()}
    if not groups or any(not cases for cases in groups.values()) or not plan["cli"]:
        parser.error("each workload needs at least one request")
    headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    with closing(connection(args.url)) as client:
        status = json.loads(request(client, "status", None, headers))
    revision = status.get("revision")
    if not revision or not status.get("ready") or status.get("stale"):
        raise RuntimeError("query service does not have a fresh revision")
    http, fingerprints = measure(args, groups, headers, revision)
    cli = measure_cli(args, plan["cli"], revision)
    evidence = {"revision": revision, "fingerprints": fingerprints}
    if args.expect_fingerprints and json.loads(args.expect_fingerprints.read_text()) != evidence:
        raise RuntimeError("query evidence differs from baseline")
    if args.fingerprints:
        args.fingerprints.write_text(json.dumps(evidence))
    print(json.dumps({"http": http, "cli": cli, "service_peak_rss_mib": peak_rss(args.pid)}, indent=2))


if __name__ == "__main__":
    os.umask(0o077)
    try:
        main()
    except RuntimeError as error:
        sys.exit(str(error))
    except (OSError, ValueError, KeyError, TypeError, http.client.HTTPException, subprocess.SubprocessError):
        sys.exit("query benchmark setup or measurement failed")
