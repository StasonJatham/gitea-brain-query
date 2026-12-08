#!/usr/bin/env python3
"""Compare live Gitea API reads with independent and batched Rust queries."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import platform
import re
import resource
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import unquote, urlsplit

sys.dont_write_bytecode = True
from benchmark import rss_mib


class BenchmarkFailure(RuntimeError):
    """A benchmark error whose message contains no inputs or response content."""


def expect(condition, message):
    if not condition:
        raise BenchmarkFailure(f"Evidence verification failed for {message}.")


class Capture:
    def __init__(self, env, profile=False):
        self.env = env
        self.stdout = []
        self.stderr = []
        self.peak_rss_mib = 0.0
        self.profile = profile
        self.system = platform.system() if profile else None

    def __call__(self, *command, input_bytes=None):
        argv = command
        if self.profile:
            flags = ("-l",) if self.system == "Darwin" else ("-f", "%M")
            timer = shutil.which("time")
            if timer is None:
                raise BenchmarkFailure("RSS profiling requires an external time command on PATH.")
            argv = (timer, *flags, *argv)
        try:
            result = subprocess.run(
                argv, input=input_bytes, env=self.env, capture_output=True, timeout=20, check=True
            )
        except subprocess.CalledProcessError as error:
            raise BenchmarkFailure(f"A benchmark subprocess exited with status {error.returncode}.") from None
        except (OSError, subprocess.SubprocessError):
            raise BenchmarkFailure("A benchmark subprocess could not complete.") from None
        self.stdout.append(result.stdout)
        self.stderr.append(result.stderr)
        if self.profile:
            if self.system == "Darwin":
                match = re.search(rb"(?m)^\s*(\d+)\s+maximum resident set size$", result.stderr)
                rss_mib = int(match[1]) / 1024**2
            else:
                rss_mib = int(result.stderr.splitlines()[-1]) / 1024
            self.peak_rss_mib = max(self.peak_rss_mib, rss_mib)
        return result.stdout


def independent_cli(run, binary, requests):
    responses = []
    for item in requests:
        options = ("--limit", str(item["limit"])) if "limit" in item else ()
        responses.append(run(binary, "query", item["op"], item["query"], *options))
    return responses


def batch_cli(run, binary, requests):
    return run(
        binary, "query", "batch", "--stdin",
        input_bytes=json.dumps({"requests": requests}).encode(),
    )


def cli_results(revision, payload, batched):
    if batched:
        envelope = json.loads(payload)
        expect(envelope["revision"] == revision and envelope["stale"] is False, "batch revision")
        items = envelope["result"]
        expect([item["op"] for item in items] == ["docs", "memory", "target"], "batch result order")
        results = [item["result"] for item in items]
    else:
        envelopes = [json.loads(response) for response in payload]
        for envelope in envelopes:
            expect(envelope["revision"] == revision and envelope["stale"] is False, "CLI revision")
        results = [envelope["result"] for envelope in envelopes]
    return results


def child_cpu_seconds():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def service_cpu_seconds(pid):
    if sys.platform == "linux":
        stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        return (int(stat[11]) + int(stat[12])) / os.sysconf("SC_CLK_TCK")
    output = subprocess.check_output(["ps", "-p", str(pid), "-o", "time="], text=True).strip()
    days, _, clock = output.rpartition("-")
    elapsed = float(days or 0) * 86400
    for unit, period in zip(reversed(clock.split(":")), (1, 60, 3600), strict=False):
        elapsed += float(unit) * period
    return elapsed


def sample_service_rss(pid, stop):
    peak = rss_mib(pid)
    while not stop.wait(0.02):
        peak = max(peak, rss_mib(pid))
    return max(peak, rss_mib(pid))


def profile_rss(args, env, cases, workflow, pid):
    capture = Capture(env, profile=True)
    with ThreadPoolExecutor(max_workers=1) as pool:
        stop = threading.Event()
        sampler = pool.submit(sample_service_rss, pid, stop) if pid is not None else None
        try:
            for number in range(args.rss_samples):
                workflow(capture, cases[number % len(cases)])
        finally:
            stop.set()
        return round(capture.peak_rss_mib, 3), sampler.result() if sampler else None


def measure(args, env, cases, workflow, verify, size_field, count_output, pid=None, http=None):
    for case in cases:
        verify(case, workflow(Capture(env), case))

    elapsed = []
    outputs = []
    wire_sizes = []
    cpu_start = service_cpu_seconds(pid) if pid is not None else None
    client_cpu_start = child_cpu_seconds()
    for number in range(args.samples):
        case = cases[number % len(cases)]
        capture = Capture(env)
        started = time.perf_counter_ns()
        evidence = workflow(capture, case)
        elapsed.append((time.perf_counter_ns() - started) / 1e6)
        verify(case, evidence)
        outputs.append(capture.stdout)
        if http == "gitea":
            wire_sizes.append(int(re.fullmatch(rb"response_body_bytes=(\d+)\n", capture.stderr[0])[1]))
        elif http == "cli":
            wire_sizes.append(sum(len(data.removesuffix(b"\n")) for data in capture.stdout))
    client_cpu = child_cpu_seconds() - client_cpu_start
    service_cpu = service_cpu_seconds(pid) - cpu_start if pid is not None else None

    client_peak, service_peak = profile_rss(args, env, cases, workflow, pid)
    elapsed.sort()
    result = {
        **{f"p{p}_ms": round(elapsed[math.ceil(args.samples * p / 100) - 1], 3) for p in (50, 95, 99)},
        "workflows_per_second": round(args.samples * 1000 / sum(elapsed), 1),
        "mean_client_subprocess_cpu_ms": round(client_cpu * 1000 / args.samples, 3),
        "mean_service_cpu_ms": round(service_cpu * 1000 / args.samples, 3)
        if service_cpu is not None else None,
        "peak_client_process_rss_mib": client_peak,
        "peak_sampled_service_process_rss_mib": service_peak,
        "commands_per_workflow": len(outputs[0]),
        "mean_stdout_bytes": round(sum(len(data) for output in outputs for data in output) / args.samples, 1),
        size_field: round(sum(count_output(data) for output in outputs for data in output) / args.samples, 1),
    }
    if http:
        result["http_requests_per_workflow"] = 5 if http == "gitea" else len(outputs[0])
        result["mean_http_response_body_bytes"] = round(sum(wire_sizes) / args.samples, 1)
    return result


def output_counter(tokenizer, root):
    if tokenizer is None:
        return "mean_stdout_whitespace_words", lambda data: len(data.decode().split())
    import tiktoken

    os.environ.setdefault("TIKTOKEN_CACHE_DIR", str(root / "tokenizer"))
    encoding = tiktoken.get_encoding(tokenizer)
    return "mean_stdout_tokens", lambda data: len(encoding.encode_ordinary(data.decode()))


def direct_gitea(run, args, scenario, tokenizer=None):
    return run(
        sys.executable, "-B", Path(__file__).with_name("direct_gitea_evidence.py"),
        args.gitea_url, args.gitea_repository, args.gitea_branch, *((tokenizer,) if tokenizer else ()),
        input_bytes=json.dumps(scenario).encode(),
    )


def scenarios_at(path):
    scenarios = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(scenarios, list) or not scenarios:
        raise BenchmarkFailure("The scenario file must contain at least one workflow.")
    shapes = {
        "docs": ("query", "path", "title", "excerpt"),
        "memory": ("query", "path", "excerpt"),
        "target": ("id", "path", "name", "status", "access_path", "access_method"),
    }
    for scenario in scenarios:
        for operation, keys in shapes.items():
            for key in keys:
                field = scenario[operation][key]
                if not isinstance(field, str) or not field.strip():
                    raise BenchmarkFailure("Required scenario strings must be nonempty.")
        if type(scenario["memory"]["line"]) is not int or scenario["memory"]["line"] < 1:
            raise BenchmarkFailure("Each memory scenario must have a positive line number.")
    return scenarios


def verify_direct(case, revision, response):
    payload = json.loads(response)
    expect(payload["revision"] == revision, "Gitea revision")
    for op in ("docs", "memory", "target"):
        expected = {key: value for key, value in case[op].items() if key not in {"query", "field"}}
        expect(payload[op] == expected, f"Gitea {op} evidence")


def case_requests(case):
    return [
        {"op": "docs", "query": case["docs"]["query"], "limit": 1},
        {"op": "memory", "query": case["memory"]["query"], "limit": 1},
        {"op": "target", "query": case["target"]["id"]},
    ]


def verify_cli(case, revision, response, batched):
    results = cli_results(revision, response, batched)
    docs, memory, target = results
    expect(len(docs) == len(memory) == 1, "one document and memory hit")
    doc, memory = docs[0], memory[0]

    def has_provenance(data, expected):
        url = urlsplit(data.get("url") or "")
        return (
            data["path"] == expected["path"]
            and unquote(url.path).endswith(f"/commit/{revision}/{expected['path']}")
            and ("line" not in expected or url.fragment == f"L{expected['line']}")
        )

    expect(
        has_provenance(doc, case["docs"]) and doc["title"] == case["docs"]["title"]
        and case["docs"]["excerpt"] in doc["snippet"],
        "CLI document evidence",
    )
    expect(
        has_provenance(memory, case["memory"]) and memory["line"] == case["memory"]["line"]
        and case["memory"]["excerpt"] in memory["snippet"],
        "CLI memory evidence",
    )
    expected = case["target"]
    expect(
        has_provenance(target, expected) and all(target[key] == expected[key] for key in ("id", "name", "status"))
        and any(
            has_provenance(access, {"path": expected["access_path"]})
            and access["method"] == expected["access_method"] for access in target["access"]
        ),
        "CLI target evidence",
    )
    return results


def run_external(args, size_field, count_output):
    if not os.environ.get("BENCHMARK_GITEA_TOKEN") or not os.environ.get("BRAIN_QUERY_TOKEN"):
        raise BenchmarkFailure("External workflows require both service tokens in the environment.")
    cases = scenarios_at(args.scenario_file)
    if len(cases) > args.samples:
        raise BenchmarkFailure("--samples must cover all external workflows.")
    gitea_env = dict(os.environ)
    gitea_env.pop("BRAIN_QUERY_TOKEN", None)
    cli_env = dict(os.environ, BRAIN_QUERY_URL=args.query_url, BRAIN_QUERY_TIMEOUT_MS="10000")
    cli_env.pop("BENCHMARK_GITEA_TOKEN", None)
    first = direct_gitea(Capture(gitea_env), args, cases[0])
    revision = json.loads(first)["revision"]
    verify_direct(cases[0], revision, first)
    modes = [("individual_cli", independent_cli), ("batch_cli", batch_cli)]
    for case in cases:
        preflight = [
            verify_cli(
                case, revision,
                action(Capture(cli_env), args.binary, case_requests(case)), action is batch_cli,
            )
            for _, action in modes
        ]
        expect(all(value == preflight[0] for value in preflight), "matching individual and batch results")
    results = {
        "workload": {
            "distinct_workflows": len(cases),
            "workflows_per_mode": args.samples,
            "rss_workflows_per_mode": args.rss_samples,
            "verified_evidence_parity": True,
        },
        "stdout_tokenizer": args.tokenizer,
        "direct_gitea": measure(
            args, gitea_env, cases, lambda run, case: direct_gitea(run, args, case),
            lambda case, value: verify_direct(case, revision, value), size_field, count_output,
            args.gitea_pid, http="gitea",
        ),
    }
    for mode, action in modes:
        results[mode] = measure(
            args, cli_env, cases,
            lambda run, case: action(run, args.binary, case_requests(case)),
            lambda case, value: verify_cli(case, revision, value, action is batch_cli), size_field,
            count_output, args.query_pid, http="cli",
        )
    if args.tokenizer:
        counts = []
        for case in cases:
            audit = json.loads(direct_gitea(Capture(gitea_env), args, case, args.tokenizer))
            expect(audit["revision"] == revision, "untimed Gitea response token audit revision")
            counts.append(audit["response_body_tokens"])
        requests, remainder = divmod(args.samples, len(cases))
        total = sum(counts) * requests + sum(counts[:remainder])
        results["direct_gitea"]["mean_raw_http_response_body_tokens"] = round(total / args.samples, 1)
        results["direct_gitea"]["raw_http_token_audit_workflows"] = len(cases)
    print(json.dumps(results, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda path: Path(path).resolve(), required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=160)
    parser.add_argument("--rss-samples", type=int, default=20)
    parser.add_argument("--tokenizer", help="Optional tiktoken encoding name, e.g. o200k_base")
    parser.add_argument("--scenario-file", type=Path, required=True, help="Local JSON workflow definitions")
    parser.add_argument("--gitea-url", required=True, help="Gitea instance base URL for external workflows")
    parser.add_argument("--gitea-repository", required=True, help="Gitea owner/repository for external workflows")
    parser.add_argument("--gitea-branch", default="main", help="Gitea branch matching the query service")
    parser.add_argument("--query-url", required=True, help="Query service base URL for external workflows")
    parser.add_argument("--gitea-pid", type=int, help="Optional local Gitea process ID")
    parser.add_argument("--query-pid", type=int, help="Optional local query service process ID")
    args = parser.parse_args()
    if args.samples < 1 or args.rss_samples < 1:
        parser.error("--samples and --rss-samples must be positive")
    if platform.system() not in {"Darwin", "Linux"}:
        parser.error("RSS profiling requires macOS or Linux")
    with tempfile.TemporaryDirectory(prefix="brain-evidence-workflow-", dir=args.scratch) as root:
        os.environ.update(LC_ALL="C", TMPDIR=root)
        try:
            size_field, count_output = output_counter(args.tokenizer, Path(root))
            run_external(args, size_field, count_output)
        except BenchmarkFailure as error:
            sys.exit(str(error))
        except Exception:
            sys.exit("Benchmark failed during setup, retrieval, evidence validation or measurement.")


if __name__ == "__main__":
    main()
