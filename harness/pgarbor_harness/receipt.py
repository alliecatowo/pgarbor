"""Save local test evidence in target/receipts. Run from harness with:

    uv run python -m pgarbor_harness.receipt rust -- -p pgarbor-common
    uv run python -m pgarbor_harness.receipt harness -- tests/test_receipt.py

Clean revisions reuse results for the identical command. Choose a new --out-dir
to rerun. Dirty results are marked and never reused. Only pass public test arguments.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Sequence

SCHEMA = "pgarbor-test-receipt/1"
REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_DIR = REPO_ROOT / "target" / "receipts"  # gitignored

# suite -> (argv, working directory relative to the repo root)
SUITES: dict[str, tuple[tuple[str, ...], str]] = {
    "rust": (("cargo", "test", "--locked"), "."),
    "harness": ((sys.executable, "-m", "pytest"), "harness"),
}

_REV = re.compile(r"[0-9a-f]{40}")
_CARGO = re.compile(r"^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;", re.M)
_PYTEST_SUMMARY = re.compile(r"\bin \d+(?:\.\d+)?s\b")
_PYTEST_COUNT = re.compile(r"(\d+) (passed|failed|skipped|errors?|xfailed|xpassed|deselected)\b")
PYTEST_NO_TESTS = 5


class ReceiptError(Exception):
    pass


@dataclass(frozen=True)
class RunResult:
    returncode: int
    output: str


Runner = Callable[[Sequence[str], Path], RunResult]


def run_command(argv: Sequence[str], cwd: Path) -> RunResult:
    """Run argv without a shell, merging stderr into stdout."""
    try:
        proc = subprocess.run(
            list(argv), cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            stdin=subprocess.DEVNULL, text=True, errors="replace", check=False,
        )
    except OSError as exc:  # missing tool, bad cwd
        return RunResult(127, f"could not start {argv[0]!r}: {exc}")
    return RunResult(proc.returncode, proc.stdout)


def git_state(root: Path, runner: Runner = run_command) -> tuple[str, bool]:
    head = runner(("git", "rev-parse", "--verify", "HEAD"), root)
    rev = head.output.strip()
    if head.returncode != 0 or not _REV.fullmatch(rev):
        raise ReceiptError(f"cannot resolve a 40-hex HEAD revision in {root}")
    status = runner(("git", "status", "--porcelain", "--untracked-files=normal"), root)
    if status.returncode != 0:
        raise ReceiptError("git status failed")
    return rev, bool(status.output.strip())


def parse_counts(suite: str, output: str) -> dict[str, int] | None:
    """Return passed/failed/skipped counts, or None if no result summary was found."""
    if suite == "rust":
        rows = _CARGO.findall(output)
        if not rows:
            return None
        return {
            "passed": sum(int(r[0]) for r in rows),
            "failed": sum(int(r[1]) for r in rows),
            "skipped": sum(int(r[2]) for r in rows),
        }
    summary = None
    for line in output.splitlines():
        if _PYTEST_SUMMARY.search(line) and (_PYTEST_COUNT.search(line) or "no tests ran" in line):
            summary = line  # the final summary line wins over anything a test printed
    if summary is None:
        return None
    raw: dict[str, int] = {}
    for n, kind in _PYTEST_COUNT.findall(summary):
        kind = "error" if kind.startswith("error") else kind
        raw[kind] = raw.get(kind, 0) + int(n)
    return {
        "passed": raw.get("passed", 0),
        "failed": raw.get("failed", 0) + raw.get("error", 0),
        "skipped": sum(raw.get(k, 0) for k in ("skipped", "deselected", "xfailed", "xpassed")),
    }


def classify(suite: str, returncode: int, counts: dict[str, int] | None) -> str:
    if returncode == 0 or (suite == "harness" and returncode == PYTEST_NO_TESTS):
        if counts is None:
            return "skipped" if returncode == PYTEST_NO_TESTS else "error"
        if counts["failed"]:
            return "failed"  # exit 0 with failures: never call that a pass
        return "passed" if counts["passed"] else "skipped"
    return "failed" if counts is not None else "error"


def receipt_path(out_dir: Path, rev: str, suite: str, dirty: bool) -> Path:
    return out_dir / f"{rev}-{suite}{'-dirty' if dirty else ''}.json"


def make_receipt(
    suite: str,
    extra: Sequence[str] = (),
    *,
    root: Path = REPO_ROOT,
    out_dir: Path = DEFAULT_DIR,
    allow_dirty: bool = False,
    runner: Runner = run_command,
    clock: Callable[[], float] = time.monotonic,
) -> tuple[Path, dict, bool]:
    """Run ``suite`` and write its receipt. Returns (path, receipt, reused)."""
    if suite not in SUITES:
        raise ReceiptError(f"unknown suite {suite!r}; choose from {sorted(SUITES)}")
    rev, dirty = git_state(root, runner)
    if dirty and not allow_dirty:
        raise ReceiptError("worktree has uncommitted changes; commit them or pass --allow-dirty")
    base, rel_cwd = SUITES[suite]
    argv = [*base, *extra]
    if extra:
        key = hashlib.sha256(json.dumps(argv).encode()).hexdigest()[:16]
        out_dir = out_dir / key
    path = receipt_path(out_dir, rev, suite, dirty)
    if path.exists() and not dirty:
        try:
            existing = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            raise ReceiptError(f"existing receipt {path} is unreadable: {exc}") from None
        if (isinstance(existing, dict) and existing.get("command") == argv
                and existing.get("revision") == rev and existing.get("suite") == suite
                and existing.get("schema") == SCHEMA and existing.get("dirty") is False
                and type(existing.get("exit_code")) is int and "duration_seconds" in existing
                and existing.get("outcome") == classify(suite, existing["exit_code"], existing.get("counts"))):
            return path, existing, True
        raise ReceiptError(f"{path} already records a different command for this revision")

    start = clock()
    result = runner(argv, root / rel_cwd)
    elapsed = clock() - start
    if git_state(root, runner) != (rev, dirty):
        raise ReceiptError("HEAD or the worktree changed while the suite ran; no receipt written")
    counts = parse_counts(suite, result.output)
    receipt = {
        "schema": SCHEMA,
        "suite": suite,
        "revision": rev,
        "dirty": dirty,
        "command": argv,
        "cwd": rel_cwd,
        "exit_code": result.returncode,
        "outcome": classify(suite, result.returncode, counts),
        "counts": counts,
        "duration_seconds": round(max(elapsed, 0.0), 3),
        # Raw output is not stored: a failing test may print secrets from the environment.
        "output_sha256": hashlib.sha256(result.output.encode("utf-8", "replace")).hexdigest(),
        "output_lines": len(result.output.splitlines()),
    }
    out_dir.mkdir(parents=True, exist_ok=True)
    data = (json.dumps(receipt, indent=2, sort_keys=True) + "\n").encode("utf-8")
    if dirty:
        path = path.with_name(f"{path.stem}-{time.time_ns()}.json")
    with path.open("xb") as output:
        output.write(data)
    return path, receipt, False


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="pgarbor_harness.receipt", description=__doc__.splitlines()[0])
    parser.add_argument("suite", choices=sorted(SUITES))
    parser.add_argument("--out-dir", type=Path, default=DEFAULT_DIR)
    parser.add_argument("--allow-dirty", action="store_true")
    parser.add_argument("extra", nargs="*", help="arguments appended to the suite command (after --)")
    args = parser.parse_intermixed_args(argv)
    try:
        path, receipt, reused = make_receipt(
            args.suite, args.extra, out_dir=args.out_dir, allow_dirty=args.allow_dirty
        )
    except ReceiptError as exc:
        print(f"receipt: {exc}", file=sys.stderr)
        return 2
    note = " (existing receipt, not rerun)" if reused else ""
    print(f"{receipt['suite']} @ {receipt['revision']}: {receipt['outcome']} "
          f"{receipt['counts']} in {receipt['duration_seconds']}s -> {path}{note}")
    return 0 if receipt["outcome"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
