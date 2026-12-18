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

# Failing test names are kept so a flaky failure can be isolated after reruns pass.
# Only names are kept (never messages or captured output), bounded and restricted to a
# conservative character set; anything else is counted in failed_tests_omitted.
MAX_FAILED_NAMES = 25
_SAFE_NAME = re.compile(r"[A-Za-z0-9_.:/()\[\] -]{1,160}")
# cargo's right-aligned status lines; a test printing "Running x" unindented is ignored.
_CARGO_TARGET = re.compile(r"^\s+(?:Running (?:.+ )?\((.+)\)|Running (\S+)|Doc-tests (\S+))\s*$")
_CARGO_RESULT_FAILED = re.compile(r"^test result: FAILED\.")
_CARGO_LISTED = re.compile(r"^    (\S.*?)\s*$")
_CARGO_HASH = re.compile(r"-[0-9a-f]{8,}$")
_PYTEST_SHORT = re.compile(r"^=+ short test summary info =+$")
_PYTEST_FAILED = re.compile(r"^(?:FAILED|ERROR) (.+?)(?: - .*)?$")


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


def _cargo_target(line: str) -> str | None:
    m = _CARGO_TARGET.match(line)
    if m is None:
        return None
    if m.group(3):
        return "doc:" + m.group(3)
    name = (m.group(1) or m.group(2)).replace("\\", "/").rsplit("/", 1)[-1]
    name = name[:-4] if name.endswith(".exe") else name
    return _CARGO_HASH.sub("", name)


def _cargo_failures(output: str) -> list[str]:
    """Names from libtest's final ``failures:`` list directly above ``test result: FAILED``.

    That list is printed after all captured output, so it is reliable even with
    --nocapture, where a test's own prints split the inline ``test x ... FAILED`` line.
    """
    lines = output.splitlines()
    names: list[str] = []
    target = None
    # A test can print a convincing failures list. Do not retain intermediate
    # lists within a binary, or accept target changes in captured stdout.
    current: list[str] = []
    in_capture = False
    for i, line in enumerate(lines):
        if line.startswith("---- ") and line.endswith(" stdout ----"):
            in_capture = True
        found = _cargo_target(line)
        if found is not None and in_capture:
            # Do not let a printed Cargo status commit an imitated list or
            # contribute text to the real target name. A new binary starts
            # with libtest's own test-count header.
            j = i + 1
            while j < len(lines) and not lines[j].strip():
                j += 1
            if j >= len(lines) or not re.fullmatch(r"running \d+ tests?", lines[j]):
                continue
            in_capture = False
        if found is not None:
            names.extend(current)
            current = []
            target = found
        elif line.startswith("test result: "):
            current = []
            if not _CARGO_RESULT_FAILED.match(line):
                continue
            j = i - 1
            while j >= 0 and not lines[j].strip():
                j -= 1
            block: list[str] = []
            while j >= 0 and (m := _CARGO_LISTED.match(lines[j])):
                block.append(m.group(1))
                j -= 1
            if j >= 0 and lines[j].strip() == "failures:":
                current = [f"{target}: {n}" if target else n for n in reversed(block)]
    names.extend(current)
    return names


def _pytest_failures(output: str) -> list[str]:
    names: list[str] = []
    in_summary = False
    for line in output.splitlines():
        if _PYTEST_SHORT.match(line):
            # A captured print can imitate an earlier short summary.
            names.clear()
            in_summary = True
        elif in_summary and (m := _PYTEST_FAILED.match(line)):
            # Parameter IDs may be derived from private fixture inputs. Keep
            # the test location only, even when the parameter looks harmless.
            names.append(m.group(1).partition("[")[0])
        elif in_summary and (line.startswith("=") or _PYTEST_SUMMARY.search(line)):
            in_summary = False
    return names


def failed_tests(suite: str, output: str) -> tuple[list[str], int]:
    """Return (bounded, sanitized failing test names, number of names omitted)."""
    raw = _cargo_failures(output) if suite == "rust" else _pytest_failures(output)
    kept: list[str] = []
    omitted = 0
    for name in dict.fromkeys(raw):
        if len(kept) < MAX_FAILED_NAMES and _SAFE_NAME.fullmatch(name):
            kept.append(name)
        else:
            omitted += 1
    return kept, omitted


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
    names, omitted = failed_tests(suite, result.output)
    if counts is not None and counts["failed"] > len(names) + omitted:
        omitted = counts["failed"] - len(names)  # never let an unnamed failure vanish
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
        "failed_tests": names,
        "failed_tests_omitted": omitted,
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
    for name in receipt.get("failed_tests") or ():
        print(f"  failed: {name}")
    if receipt.get("failed_tests_omitted"):
        print(f"  ({receipt['failed_tests_omitted']} more failing names omitted)")
    return 0 if receipt["outcome"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
