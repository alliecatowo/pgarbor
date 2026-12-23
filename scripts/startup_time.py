#!/usr/bin/env python3
"""Measure how long pgarbor takes to start, and flag a slowdown against another build.

  startup_time.py measure BINARY [--runs N] [--out FILE]
      Time `BINARY version` and a one-statement run (`shell FILE -c 'select 1'`) on a fresh
      database, N times each (default 15). Prints the median of each in milliseconds. With --out,
      also writes the numbers as JSON.

  startup_time.py compare HEAD.json BASE.json [--factor 1.25] [--slack-ms 5]
      Flag each measurement where HEAD's median is more than FACTOR times BASE's median plus
      SLACK ms. Prints a GitHub `::warning::` annotation per flag when GITHUB_ACTIONS is set. It
      never fails: a slowdown on a shared runner is a reason to look, not a verdict.

Only the standard library is used. Exit status: 0 for a measurement or a comparison, 2 for a
usage or setup problem.
"""
import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time

STATEMENT = "select 1"


def timed(argv, runs):
    """Median wall time in milliseconds of `argv` over `runs` runs, after one warm-up run."""
    subprocess.run(argv, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    samples = []
    for _ in range(runs):
        started = time.perf_counter()
        subprocess.run(argv, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
        samples.append((time.perf_counter() - started) * 1000.0)
    return round(statistics.median(samples), 2)


def measure(binary, runs):
    """The two startup numbers for one binary."""
    with tempfile.TemporaryDirectory(prefix="pgarbor-startup-") as work:
        db = os.path.join(work, "startup.pga")
        subprocess.run([binary, "init", db], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
        return {
            "version_ms": timed([binary, "version"], runs),
            "one_statement_ms": timed([binary, "shell", db, "-c", STATEMENT], runs),
        }


def compare(head, base, factor, slack_ms):
    """One line per measurement that is flagged. `head` and `base` are the measure() dicts."""
    flags = []
    for key in sorted(set(head) & set(base)):
        limit = base[key] * factor + slack_ms
        if head[key] > limit:
            flags.append(f"{key}: {head[key]} ms against {base[key]} ms (limit {limit:.2f} ms)")
    return flags


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    m = sub.add_parser("measure")
    m.add_argument("binary")
    m.add_argument("--runs", type=int, default=15)
    m.add_argument("--out")
    c = sub.add_parser("compare")
    c.add_argument("head")
    c.add_argument("base")
    c.add_argument("--factor", type=float, default=1.25)
    c.add_argument("--slack-ms", type=float, default=5.0)
    args = parser.parse_args(argv)

    if args.command == "measure":
        if args.runs < 1:
            print("--runs must be at least 1", file=sys.stderr)
            return 2
        try:
            numbers = measure(args.binary, args.runs)
        except (OSError, subprocess.CalledProcessError) as error:
            print(f"could not measure {args.binary}: {error}", file=sys.stderr)
            return 2
        for key, value in numbers.items():
            print(f"{key} {value}")
        if args.out:
            with open(args.out, "w", encoding="utf-8") as handle:
                json.dump(numbers, handle, indent=2)
                handle.write("\n")
        return 0

    try:
        with open(args.head, encoding="utf-8") as handle:
            head = json.load(handle)
        with open(args.base, encoding="utf-8") as handle:
            base = json.load(handle)
    except (OSError, ValueError) as error:
        print(f"could not read measurements: {error}", file=sys.stderr)
        return 2
    flags = compare(head, base, args.factor, args.slack_ms)
    if not flags:
        print("startup: no slowdown flagged")
    for flag in flags:
        if os.environ.get("GITHUB_ACTIONS"):
            print(f"::warning title=Startup slowdown::{flag}")
        else:
            print(f"startup slowdown: {flag}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
