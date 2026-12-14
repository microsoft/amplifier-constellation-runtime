#!/usr/bin/env python3
"""Run independent Python test suites concurrently with isolated temp directories."""

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import time


def default_jobs() -> int:
    return max(1, min(6, os.cpu_count() or 4))


def positive_int(value: str) -> int:
    parsed = int(value)
    if parsed < 1:
        raise argparse.ArgumentTypeError("must be >= 1")
    return parsed


def run_suite(spec: str, python_exe: str, cwd: Path) -> dict:
    argv = shlex.split(spec)
    if not argv:
        return {
            "spec": spec,
            "returncode": 2,
            "elapsed": 0.0,
            "stdout": "",
            "stderr": "Empty test specification\n",
        }
    started = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="runtime-pytest-") as tmp:
        env = dict(os.environ)
        env["TMPDIR"] = tmp
        env["TEMP"] = tmp
        env["TMP"] = tmp
        completed = subprocess.run(
            [python_exe, *argv],
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    elapsed = time.monotonic() - started
    return {
        "spec": spec,
        "returncode": completed.returncode,
        "elapsed": elapsed,
        "stdout": completed.stdout,
        "stderr": completed.stderr,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "-j",
        "--jobs",
        type=positive_int,
        default=default_jobs(),
        help="Maximum concurrent test suites (default: min(6, cpu_count))",
    )
    parser.add_argument(
        "--python",
        default=sys.executable,
        help="Python interpreter used to run each suite (default: current interpreter)",
    )
    parser.add_argument(
        "suites",
        nargs="+",
        help="Test scripts or 'script.py TestCase.test_method' specs to run",
    )
    args = parser.parse_args(argv)

    cwd = Path.cwd()
    total = len(args.suites)
    workers = min(args.jobs, total)
    started = time.monotonic()
    failures: list[dict] = []

    print(f"Running {total} Python test suites with {workers} workers...", flush=True)
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = {
            pool.submit(run_suite, spec, args.python, cwd): spec
            for spec in args.suites
        }
        completed_count = 0
        for future in as_completed(futures):
            result = future.result()
            completed_count += 1
            if result["returncode"] == 0:
                print(
                    f"[{completed_count:2d}/{total:2d}] PASS  {result['spec']} ({result['elapsed']:.1f}s)",
                    flush=True,
                )
            else:
                failures.append(result)
                print(
                    f"[{completed_count:2d}/{total:2d}] FAIL  {result['spec']} "
                    f"(exit {result['returncode']}, {result['elapsed']:.1f}s)",
                    flush=True,
                )

    wall = time.monotonic() - started
    if failures:
        failures.sort(key=lambda item: args.suites.index(item["spec"]))
        for item in failures:
            print(f"\n===== FAIL: {item['spec']} (exit {item['returncode']}) =====", flush=True)
            if item["stdout"]:
                print("--- stdout ---", flush=True)
                print(item["stdout"], end="" if item["stdout"].endswith("\n") else "\n", flush=True)
            if item["stderr"]:
                print("--- stderr ---", flush=True)
                print(item["stderr"], end="" if item["stderr"].endswith("\n") else "\n", flush=True)
        failed_names = ", ".join(item["spec"] for item in failures)
        print(
            f"\n{len(failures)}/{total} Python test suites failed in {wall:.1f}s ({workers} workers): {failed_names}",
            flush=True,
        )
        return 1

    print(f"{total}/{total} Python test suites passed in {wall:.1f}s ({workers} workers)", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
