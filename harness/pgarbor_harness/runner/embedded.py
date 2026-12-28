"""Recorded-corpus campaign against PGArbor; preserves the recorded comparator policy.

Single-session cases made of SQL and reconnect steps run socket-free, one fresh Rust process/database per case.
Protocol, multi-session, restart and capability-dependent cases run over the wire against a fresh
``pgarbor serve`` when the ``pgarbor`` binary is built beside the example, else they are BLOCKED.
Only those records (``transport: server``) say anything about wire behavior.
"""
from __future__ import annotations
import argparse
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import re
import select
import subprocess
import sys
import threading
import time
from ..cases.loader import load_corpus
from ..compare.classify import classify
from ..compare.normalize import has_legacy_oid_values
from ..compare.typed import compare_transcripts
from ..config import DIFFERENTIAL_SESSION_GUCS
from ..model import ExpectedFile, Outcome, Transcript, expected_path
from .differential import run_case as run_over_wire
from .targets import PgarborCommand, PgarborTarget, TargetStartError


_REAL_SUBPROCESS_RUN = subprocess.run
_VALID_RESULT_KINDS = frozenset({"rows", "command", "error", "empty", "description", "copy_out"})
_VALID_TXN_STATUSES = frozenset({"I", "T", "E", "A", "U"})
_COLUMN_OPT_INT_FIELDS = ("typmod", "format", "table_oid", "column_attnum")
_LOWER_HEX_RE = re.compile(r"^(?:[0-9a-f]{2})*$")
_ERROR_OPT_STR_FIELDS = (
    "detail", "hint", "position", "internal_position", "internal_query",
    "context", "schema_name", "table_name", "column_name", "datatype_name", "constraint_name",
)
_NOTICE_OPT_STR_FIELDS = ("detail", "hint", "context")


def _is_strict_int(v) -> bool:
    return isinstance(v, int) and not isinstance(v, bool)


def _reject_json_constant(constant: str):
    raise ValueError(f"invalid JSON constant: {constant}")


def _validate_raw_transcript(case, raw_transcript: dict) -> None:
    """Reject malformed/partial bridge transcripts strictly before Model coercion."""
    for req_key in ("case_id", "endpoint", "setup", "steps"):
        if req_key not in raw_transcript:
            raise KeyError(f"transcript missing required key {req_key!r}")
    case_id = raw_transcript["case_id"]
    if not isinstance(case_id, str) or case_id != case.id:
        raise ValueError(f"transcript case_id {case_id!r} != {case.id!r}")
    endpoint = raw_transcript["endpoint"]
    if endpoint != "target":
        raise ValueError(f"transcript endpoint {endpoint!r} != 'target'")
    for key in ("setup", "steps"):
        if not isinstance(raw_transcript[key], list):
            raise TypeError(f"transcript {key} must be a list")

    expected_setup = [(0, "setup", "sql")] if case.setup else []
    expected_steps = [(i, spec.session, spec.kind) for i, spec in enumerate(case.steps)]
    if len(raw_transcript["setup"]) != len(expected_setup):
        raise ValueError(
            f"transcript setup length {len(raw_transcript['setup'])} != {len(expected_setup)}"
        )
    if len(raw_transcript["steps"]) != len(expected_steps):
        raise ValueError(
            f"transcript steps length {len(raw_transcript['steps'])} != {len(expected_steps)}"
        )

    sections = (
        ("setup", expected_setup, raw_transcript["setup"]),
        ("steps", expected_steps, raw_transcript["steps"]),
    )
    for sec_name, expected_meta, raw_steps in sections:
        for (exp_idx, exp_session, exp_kind), raw_step in zip(expected_meta, raw_steps):
            if not isinstance(raw_step, dict):
                raise TypeError(f"transcript {sec_name} entry must be an object")
            for req_key in ("index", "session", "kind", "results", "notices", "txn_status"):
                if req_key not in raw_step:
                    raise KeyError(f"step missing required key {req_key!r}")
            idx = raw_step["index"]
            if not _is_strict_int(idx) or idx != exp_idx:
                raise ValueError(f"{sec_name} step index {idx!r} != {exp_idx!r}")
            session = raw_step["session"]
            if not isinstance(session, str) or session != exp_session:
                raise ValueError(f"{sec_name} step session {session!r} != {exp_session!r}")
            step_kind = raw_step["kind"]
            if not isinstance(step_kind, str) or step_kind != exp_kind:
                raise ValueError(f"{sec_name} step kind {step_kind!r} != {exp_kind!r}")
            txn_status = raw_step["txn_status"]
            if not isinstance(txn_status, str) or txn_status not in _VALID_TXN_STATUSES:
                raise ValueError(f"invalid txn_status {txn_status!r}")
            if "blocked_observed" in raw_step:
                bo = raw_step["blocked_observed"]
                if bo is not None and not isinstance(bo, bool):
                    raise TypeError("step blocked_observed must be a bool or null")
            for bool_field in ("timed_out", "connection_lost"):
                if bool_field in raw_step and not isinstance(raw_step[bool_field], bool):
                    raise TypeError(f"step {bool_field} must be a bool")
            if "harness_error" in raw_step:
                he = raw_step["harness_error"]
                if he is not None and not isinstance(he, str):
                    raise TypeError("step harness_error must be a string or null")
            if "elapsed_ms" in raw_step and not _is_strict_int(raw_step["elapsed_ms"]):
                raise TypeError("step elapsed_ms must be an int")
            if not isinstance(raw_step["results"], list) or not isinstance(raw_step["notices"], list):
                raise TypeError("step results and notices must be lists")

            for raw_res in raw_step["results"]:
                if not isinstance(raw_res, dict):
                    raise TypeError("step result must be an object")
                if "kind" not in raw_res:
                    raise KeyError("step result missing 'kind'")
                kind = raw_res["kind"]
                if not isinstance(kind, str) or kind not in _VALID_RESULT_KINDS:
                    raise ValueError(f"invalid result kind {kind!r}")
                if "command_tag" in raw_res:
                    tag = raw_res["command_tag"]
                    if tag is not None and not isinstance(tag, str):
                        raise TypeError("result command_tag must be a string or null")
                if "param_type_oids" in raw_res and raw_res["param_type_oids"] is not None:
                    oids = raw_res["param_type_oids"]
                    if not isinstance(oids, list) or any(not _is_strict_int(oid) for oid in oids):
                        raise TypeError("result param_type_oids must be a list of ints or null")
                raw_cols = raw_res.get("columns", [])
                if not isinstance(raw_cols, list):
                    raise TypeError("result columns must be a list")
                for col in raw_cols:
                    if not isinstance(col, dict):
                        raise TypeError("column descriptor must be an object")
                    if "name" not in col or not isinstance(col["name"], str):
                        raise TypeError("column name must be a string")
                    if "type_oid" not in col or not _is_strict_int(col["type_oid"]):
                        raise TypeError("column type_oid must be an int")
                    for int_field in _COLUMN_OPT_INT_FIELDS:
                        if int_field in col and not _is_strict_int(col[int_field]):
                            raise TypeError(f"column {int_field} must be an int")
                raw_rows = raw_res.get("rows", [])
                if not isinstance(raw_rows, list):
                    raise TypeError("result rows must be a list of lists")
                for row in raw_rows:
                    if not isinstance(row, list):
                        raise TypeError("result rows must be a list of lists")
                    for cell in row:
                        if cell is None or isinstance(cell, str):
                            continue
                        if (
                            isinstance(cell, dict)
                            and set(cell) == {"hex"}
                            and isinstance(cell["hex"], str)
                            and _LOWER_HEX_RE.fullmatch(cell["hex"]) is not None
                        ):
                            continue
                        raise TypeError("result cell must be string, null, or lowercase hex object")
                # An error result keeps whatever rows arrived before the error.
                if kind not in ("rows", "copy_out", "error") and raw_rows:
                    raise ValueError(f"non-row result {kind!r} carries rows")
                if kind == "empty" and (raw_cols or raw_res.get("command_tag") is not None):
                    raise ValueError("empty result must not carry columns or command_tag")

                raw_err = raw_res.get("error")
                if kind == "error":
                    if not isinstance(raw_err, dict):
                        raise TypeError("error result requires an error object")
                    sev = raw_err.get("severity")
                    sqlstate = raw_err.get("sqlstate")
                    msg = raw_err.get("message")
                    if (
                        not isinstance(sev, str)
                        or not sev
                        or not isinstance(sqlstate, str)
                        or len(sqlstate) != 5
                        or not isinstance(msg, str)
                    ):
                        raise ValueError("malformed error payload in error result")
                    for opt_field in _ERROR_OPT_STR_FIELDS:
                        if opt_field in raw_err and raw_err[opt_field] is not None and not isinstance(raw_err[opt_field], str):
                            raise TypeError(f"error.{opt_field} must be a string or null")
                elif raw_err is not None:
                    raise ValueError(f"non-error result {kind!r} carries error object")

            for raw_notice in raw_step["notices"]:
                if not isinstance(raw_notice, dict):
                    raise TypeError("notice entry must be an object")
                sev = raw_notice.get("severity")
                sqlstate = raw_notice.get("sqlstate")
                msg = raw_notice.get("message")
                if (
                    not isinstance(sev, str)
                    or not sev
                    or not isinstance(sqlstate, str)
                    or len(sqlstate) != 5
                    or not isinstance(msg, str)
                ):
                    raise ValueError("malformed notice payload")
                for opt_field in _NOTICE_OPT_STR_FIELDS:
                    if opt_field in raw_notice and raw_notice[opt_field] is not None and not isinstance(raw_notice[opt_field], str):
                        raise TypeError(f"notice.{opt_field} must be a string or null")


def _wire_requirement(case):
    if any(s.is_async or s.kind not in ("sql", "reconnect") for s in case.steps):
        return "embedded_step_capability"
    if len({s.session for s in case.steps}) > 1:
        return "embedded_multi_session"
    if missing := set(case.required_capabilities) & {"server-restart", "extended-protocol", "wire-protocol"}:
        return "embedded_required_capability:" + sorted(missing)[0]
    return None


class _BatchPool:
    """Thread-local persistent ``embedded_case --batch`` NDJSON workers.

    On timeout, EOF, exit, or malformed JSON, the worker is killed and the caller
    falls back to single-process execution so CRASH/HANG/stderr semantics stay identical.
    """

    def __init__(self, binary: Path, root: Path) -> None:
        self.binary = binary
        self.root = root
        self._local = threading.local()
        self._lock = threading.Lock()
        self._all: list[subprocess.Popen[bytes]] = []

    def _spawn(self) -> subprocess.Popen[bytes]:
        proc = subprocess.Popen(
            [str(self.binary), "--batch"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=self.root,
        )
        with self._lock:
            self._all.append(proc)
        self._local.proc = proc
        return proc

    def _kill_local(self) -> None:
        proc: subprocess.Popen[bytes] | None = getattr(self._local, "proc", None)
        self._local.proc = None
        if proc is None:
            return
        try:
            proc.kill()
        except OSError:
            pass
        for pipe in (proc.stdin, proc.stdout, proc.stderr):
            if pipe is not None:
                try:
                    pipe.close()
                except OSError:
                    pass
        try:
            proc.wait(timeout=2)
        except (OSError, subprocess.TimeoutExpired):
            pass

    def run_request(self, payload: bytes, timeout: float) -> tuple[bytes | None, float]:
        """Return (stdout_line_bytes, elapsed_s) or (None, elapsed_s) if fallback needed."""
        proc: subprocess.Popen[bytes] | None = getattr(self._local, "proc", None)
        if proc is None or proc.poll() is not None:
            self._kill_local()
            proc = self._spawn()
        start = time.monotonic()
        assert proc.stdin is not None and proc.stdout is not None
        try:
            proc.stdin.write(payload + b"\n")
            proc.stdin.flush()
            deadline = start + timeout
            fd = proc.stdout.fileno()
            buf = getattr(self._local, "buf", b"")
            while True:
                nl = buf.find(b"\n")
                if nl != -1:
                    line = buf[:nl]
                    self._local.buf = buf[nl + 1:]
                    return line, time.monotonic() - start
                rem = deadline - time.monotonic()
                if rem <= 0:
                    self._local.buf = b""
                    self._kill_local()
                    return None, time.monotonic() - start
                ready, _, _ = select.select([fd], [], [], min(rem, 0.25))
                if not ready:
                    if proc.poll() is not None:
                        self._local.buf = b""
                        self._kill_local()
                        return None, time.monotonic() - start
                    continue
                chunk = os.read(fd, 65536)
                if not chunk:
                    self._local.buf = b""
                    self._kill_local()
                    return None, time.monotonic() - start
                buf += chunk
                if len(buf) > 64 * 1024 * 1024:
                    self._local.buf = b""
                    self._kill_local()
                    return None, time.monotonic() - start
        except (OSError, ValueError):
            self._local.buf = b""
            self._kill_local()
            return None, time.monotonic() - start

    def close(self) -> None:
        with self._lock:
            procs = list(self._all)
            self._all.clear()
        for proc in procs:
            try:
                if proc.stdin is not None:
                    proc.stdin.close()
            except OSError:
                pass
        for proc in procs:
            try:
                proc.wait(timeout=2)
            except (OSError, subprocess.TimeoutExpired):
                try:
                    proc.kill()
                    proc.wait(timeout=2)
                except (OSError, subprocess.TimeoutExpired):
                    pass
            for pipe in (proc.stdout, proc.stderr):
                if pipe is not None:
                    try:
                        pipe.close()
                    except OSError:
                        pass


_SLOW_EMBEDDED_CASES = frozenset({
    "btree-index.delete-vacuum-reinsert",
    "gin.posting-tree-large",
})


def _needs_dedicated_server(case) -> bool:
    return bool(
        getattr(case, "needs_restart", False)
        or getattr(case, "touches_cluster_globals", False)
        or "server-restart" in getattr(case, "required_capabilities", ())
    )


def run_case(case, binary: Path, root: Path, out: Path, timeout: float, server=None, server_error=None, batch_pool=None,
             restart_server=None, restart_server_error=None):
    record = {"case_id": case.id, "family": case.family, "selected": 1,
              "reference_valid": False, "executed": False, "transport": "embedded"}
    def verdict(outcome, reason):
        return dict(record, outcome=outcome, reason=reason)
    if case.quarantine is not None:
        return verdict("INVALID_CASE", "quarantined")
    path = expected_path(root / "tests/expected", case.id)
    if not path.is_file():
        return verdict("BLOCKED", "reference_missing")
    expected = ExpectedFile.load(path)
    if expected.case_sha256 != case.sha256:
        return verdict("BLOCKED", "reference_stale")
    if has_legacy_oid_values(expected.transcript):
        return verdict("BLOCKED", "reference_normalization_stale")
    record["reference_valid"] = True
    if blocked := _wire_requirement(case):
        use_dedicated = _needs_dedicated_server(case)
        active_server = restart_server if use_dedicated else server
        active_err = restart_server_error if use_dedicated else server_error
        server_dir = out / ("server-restart" if use_dedicated else "server")
        if active_err is not None:
            return dict(verdict("HARNESS_ERROR", "server_start_failed"), transport="server",
                        bridge_error=active_err)
        if active_server is None:
            return verdict("BLOCKED", blocked)
        record["timeout_seconds"] = timeout
        result = run_over_wire(case, active_server, root / "tests/expected", server_dir,
                               reruns=0, timeout=timeout).to_json()
        return dict(record, transport="server", executed=result["outcome"] not in ("BLOCKED", "HARNESS_ERROR"),
                    outcome=result["outcome"], reason=result["reason"], signature=result["signature"],
                    diffs=result["diffs"][:10], duration_ms=result["duration_ms"])
    request = {"id": case.id, "setup": case.setup, "gucs": DIFFERENTIAL_SESSION_GUCS,
               "steps": [dict(s.payload, kind=s.kind, session=s.session) for s in case.steps]}
    payload = json.dumps(request).encode("utf-8")
    start = time.monotonic()
    record["executed"] = True
    record["timeout_seconds"] = timeout
    stdout_raw: bytes | str | None = None
    if batch_pool is not None:
        raw_line, _ = batch_pool.run_request(payload, timeout)
        if raw_line is not None:
            try:
                candidate = raw_line.decode("utf-8")
                parsed = json.loads(candidate, parse_constant=_reject_json_constant)
                if isinstance(parsed, dict) and ("transcript" in parsed or "bridge_error" in parsed):
                    stdout_raw = candidate
                    record["duration_ms"] = int((time.monotonic() - start) * 1000)
            except (ValueError, RecursionError):
                stdout_raw = None
    if stdout_raw is None:
        try:
            proc = subprocess.run([str(binary)], input=payload,
                                  capture_output=True, timeout=timeout, cwd=root)
        except subprocess.TimeoutExpired:
            # Keep the elapsed time so a slow-but-finite case can be told apart on retry (#43).
            record["duration_ms"] = int((time.monotonic() - start) * 1000)
            return verdict("HANG", "embedded_process_timeout")
        record["duration_ms"] = int((time.monotonic() - start) * 1000)
        stderr_text = (proc.stderr.decode("utf-8", errors="replace")
                       if isinstance(proc.stderr, bytes) else proc.stderr or "")
        if proc.returncode:
            (out / "errors" / (case.id + ".stderr")).write_text(stderr_text)
            return verdict("CRASH", f"embedded_exit:{proc.returncode}")
        stdout_raw = proc.stdout

    def protocol_error(message):
        record["executed"] = False  # no trustworthy transcript, not SQL compatibility evidence
        record["bridge_error"] = message
        return verdict("HARNESS_ERROR", "embedded_protocol_error")

    try:
        stdout_text = stdout_raw.decode("utf-8") if isinstance(stdout_raw, bytes) else stdout_raw
        response = json.loads(stdout_text, parse_constant=_reject_json_constant)
    except (ValueError, RecursionError) as e:  # includes JSON and Unicode decode errors
        return protocol_error(f"invalid bridge JSON: {e}")
    if not isinstance(response, dict):
        return protocol_error(f"invalid bridge response type: {type(response).__name__}")
    if "bridge_error" in response:
        record["executed"] = False  # no complete transcript, not SQL compatibility evidence
        record["bridge_error"] = response["bridge_error"]
        return verdict("HARNESS_ERROR", "embedded_transport_error")
    raw_transcript = response.get("transcript")
    if not isinstance(raw_transcript, dict):
        return protocol_error("missing transcript in bridge response")
    try:
        _validate_raw_transcript(case, raw_transcript)
        transcript = Transcript.from_json(raw_transcript)
    except (AttributeError, KeyError, RecursionError, TypeError, ValueError) as e:
        return protocol_error(f"malformed bridge transcript: {e}")
    result = classify(case, expected.transcript, transcript,
                      compare_transcripts(case, expected.transcript, transcript))
    if result.outcome.value == "HARNESS_ERROR":
        record["executed"] = False
    (out / "transcripts" / (case.id + ".json")).write_text(json.dumps(transcript.to_json(), indent=2) + "\n")
    return dict(record, outcome=result.outcome.value, reason=result.reason,
                signature=result.signature,
                diffs=[d.to_json() for d in result.diffs[:10]])


MAX_RETRY_TIMEOUT = 300.0
MAX_RETRY_CASES = 10


def retry_main(argv=None):
    """Diagnostic only: rerun named cases from a finished campaign with a longer, bounded
    timeout. The original results.jsonl is read, never written; retry records carry the
    original outcome and elapsed time beside the retry outcome. Not a campaign result."""
    p = argparse.ArgumentParser(prog="embedded retry", description=retry_main.__doc__)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--original", type=Path, required=True,
                   help="output directory of the original campaign (contains results.jsonl)")
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--case", action="append", required=True, dest="cases")
    p.add_argument("--timeout", type=float, default=60)
    args = p.parse_args(argv)
    if not 0 < args.timeout <= MAX_RETRY_TIMEOUT:
        p.error(f"--timeout must be in (0, {MAX_RETRY_TIMEOUT:g}] seconds")
    wanted = list(dict.fromkeys(args.cases))
    if len(wanted) > MAX_RETRY_CASES:
        p.error(f"at most {MAX_RETRY_CASES} cases per diagnostic retry")
    root = Path(__file__).resolve().parents[3]
    binary = args.binary.resolve()
    original = args.original.resolve()
    out = args.out.resolve()
    results = original / "results.jsonl"
    if not results.is_file():
        p.error(f"original results not found: {results}")
    if out == original or (out.exists() and any(out.iterdir())):
        p.error("output directory must be fresh and distinct from the original run")
    prior = {}
    for number, line in enumerate(results.read_bytes().splitlines(), 1):
        if not line.strip():
            continue
        try:
            rec = json.loads(line)
            if not isinstance(rec["case_id"], str) or not isinstance(rec["outcome"], str):
                raise ValueError
        except (ValueError, KeyError, TypeError):
            p.error(f"invalid original result at {results} line {number}")
        prior[rec["case_id"]] = rec
    absent = [c for c in wanted if c not in prior]
    if absent:
        p.error("case not in original results: " + ", ".join(absent))
    corpus = {c.id: c for c in load_corpus(root / "tests/cases", root).cases}
    absent = [c for c in wanted if c not in corpus]
    if absent:
        p.error("case not in corpus: " + ", ".join(absent))
    for name in ("transcripts", "errors"):
        (out / name).mkdir(parents=True, exist_ok=True)
    import resource
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    records = []
    with (out / "retry.jsonl").open("w") as log:
        for case_id in wanted:  # sequential: no contention inflating the elapsed time
            try:
                retry = run_case(corpus[case_id], binary, root, out, args.timeout)
            except Exception as e:
                retry = dict(case_id=case_id, executed=False, outcome="HARNESS_ERROR", reason=repr(e))
            orig = prior[case_id]
            record = {"case_id": case_id, "diagnostic_retry": True,
                      "original": {k: orig.get(k) for k in
                                   ("outcome", "reason", "duration_ms", "timeout_seconds")},
                      "retry": retry}
            log.write(json.dumps(record) + "\n"); log.flush()
            records.append(record)
    summary = dict(kind="embedded diagnostic retry; not campaign evidence", binary=str(binary),
                   binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                   original=str(results), timeout_seconds=args.timeout,
                   cases={r["case_id"]: {"original": r["original"]["outcome"],
                                         "retry": r["retry"]["outcome"]} for r in records})
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps(summary, indent=2))
    return 0 if all(r["retry"]["outcome"] == "PASS" for r in records) else 1


def _load_baseline(path: Path) -> dict[str, str]:
    prior = {}
    with path.open(encoding="utf-8") as ledger:
        for number, line in enumerate(ledger, 1):
            if not line.strip():
                continue
            try:
                record = json.loads(line)
                case_id = record["case_id"]
                outcome = Outcome(record["outcome"])
                if not isinstance(case_id, str) or not case_id or case_id in prior:
                    raise ValueError
            except (KeyError, TypeError, ValueError) as e:
                raise ValueError(f"invalid baseline result at {path} line {number}") from e
            prior[case_id] = outcome.value
    return prior


def _print_summary(summary, records, results, baseline_path, baseline):
    totals = Counter()
    for counts in summary["families"].values():
        totals.update(counts)
    selected = summary["selected"]
    print(f"Embedded parity: {totals['PASS']}/{selected} passed, "
          f"{selected - totals['PASS']} non-PASS, {totals['executed']} executed, "
          f"{totals['reference_valid']} valid references")
    other = [f"{outcome.value} {totals[outcome.value]}" for outcome in Outcome
             if not outcome.is_pass and totals[outcome.value]]
    if other:
        print("Outcomes: " + ", ".join(other))
    if baseline is not None:
        shared = [r for r in records if r["case_id"] in baseline]
        delta = Counter()
        changed = 0
        regressions = []
        for record in shared:
            previous = baseline[record["case_id"]]
            current = record["outcome"]
            if previous == current:
                continue
            changed += 1
            delta[current] += 1
            delta[previous] -= 1
            if previous == "PASS" and current != "PASS":
                regressions.append(record["case_id"])
        changes = [f"{outcome.value} {delta[outcome.value]:+d}" for outcome in Outcome
                   if delta[outcome.value]]
        print(f"Baseline: {baseline_path}")
        if shared:
            counts = ", ".join(changes) or "outcome totals unchanged"
            delta_text = f"{counts}, {changed} case(s) changed outcome"
        else:
            delta_text = "no overlap"
        print(f"Delta ({len(shared)}/{selected} cases in both): {delta_text}")
        print(f"Regressions (PASS to non-PASS): {len(regressions)}"
              + (f" ({', '.join(regressions[:5])})" if regressions else ""))
    else:
        print("Delta and regressions: supply --baseline to compare")
    process_crashes = sum(r["reason"].startswith("embedded_exit:") for r in records
                          if r["outcome"] == "CRASH")
    internal_errors = sum(r["reason"] == "crash:internal_error" for r in records)
    print(f"Severe: CRASH {totals['CRASH']} ({process_crashes} process exits, "
          f"{internal_errors} XX000), HANG {totals['HANG']}, "
          f"CORRUPTION {totals['CORRUPTION']}, HARNESS_ERROR {totals['HARNESS_ERROR']}")
    failures = [r["case_id"] for r in records if r["executed"] and r["outcome"] != "PASS"]
    print("First executed non-PASS SQL cases: " + (", ".join(failures[:5]) or "none"))
    print(f"Results: {results}")


def main(argv=None):
    argv = sys.argv[1:] if argv is None else list(argv)
    if argv[:1] == ["retry"]:
        return retry_main(argv[1:])
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--family", action="append", default=[])
    p.add_argument("--jobs", type=int, default=4)
    p.add_argument("--timeout", type=float, default=5)
    p.add_argument("--baseline", type=Path, metavar="RESULTS_JSONL",
                   help="prior embedded results ledger (for ./check, set "
                        "PGARBOR_CHECK_BASELINE to its absolute path)")
    output = p.add_mutually_exclusive_group()
    output.add_argument("--summary", action="store_true", help="print a short human-readable report")
    output.add_argument("--json", action="store_true", help="print the legacy JSON report")
    args = p.parse_args(argv)
    baseline_path = args.baseline
    if baseline_path is None and not args.json:
        if configured_baseline := os.environ.get("PGARBOR_CHECK_BASELINE"):
            baseline_path = Path(configured_baseline)
    human = args.summary or (not args.json and (baseline_path is not None or sys.stdout.isatty()))
    baseline = None
    if baseline_path is not None and human:
        try:
            baseline = _load_baseline(baseline_path)
        except (OSError, ValueError) as e:
            p.error(str(e))
    root = Path(__file__).resolve().parents[3]
    binary = args.binary.resolve()
    out = args.out.resolve()
    if out.exists() and any(out.iterdir()):
        p.error("output directory must be fresh")
    for name in ("transcripts", "errors"):
        (out / name).mkdir(parents=True, exist_ok=True)
    corpus = load_corpus(root / "tests/cases", root)
    cases = [c for c in corpus.cases if not args.family or c.family in args.family]
    if not cases:
        p.error("selection is empty")
    import resource
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    families = defaultdict(Counter)
    start = time.monotonic()
    results = out / "results.jsonl"
    records = []
    server = None
    restart_server = None
    server_binary = binary.parent.parent / "pgarbor"
    over_wire = {}
    wire_case_ids: set[str] = set()
    if server_binary.is_file():
        wire_cases = [c for c in cases if _wire_requirement(c)]
        wire_case_ids = {c.id for c in wire_cases}
        need_shared = any(not _needs_dedicated_server(c) for c in wire_cases)
        need_dedicated = any(_needs_dedicated_server(c) for c in wire_cases)
        if need_shared:
            shared_cmd = PgarborCommand(
                binary=str(server_binary),
                serve=PgarborCommand(binary=str(server_binary)).serve + ("-c", "fsync=off"),
            )
            server = PgarborTarget(out / "server", command=shared_cmd, shared_server=True)
            try:
                server.start()
            except TargetStartError as e:
                over_wire["server_error"] = str(e)
                server = None
            else:
                over_wire["server"] = server
        if need_dedicated:
            restart_server = PgarborTarget(
                out / "server-restart",
                command=PgarborCommand(binary=str(server_binary)),
                shared_server=False,
            )
            try:
                restart_server.start()
            except TargetStartError as e:
                over_wire["restart_server_error"] = str(e)
                restart_server = None
            else:
                over_wire["restart_server"] = restart_server
    # Dispatch known slow cases and wire cases first to eliminate tail latency across workers,
    # while recording results in the original corpus order.
    dispatch = sorted(
        cases,
        key=lambda c: (0 if c.id in _SLOW_EMBEDDED_CASES else 1, 0 if c.id in wire_case_ids else 1),
    )
    use_batch = (
        os.environ.get("PGARBOR_EMBEDDED_BATCH", "1") != "0"
        and os.environ.get("PYTEST_CURRENT_TEST") is None
        and binary.is_file()
        and subprocess.run is _REAL_SUBPROCESS_RUN
    )
    batch_pool = _BatchPool(binary, root) if use_batch else None
    if batch_pool is not None:
        over_wire["batch_pool"] = batch_pool
    # Non-restart wire cases share one fsync=off server (distinct CREATE DATABASE per case);
    # restart and cluster-global cases run on isolated servers with default durability.
    try:
        with results.open("w") as log, ThreadPoolExecutor(max_workers=args.jobs) as pool:
            def execute(c):
                try:
                    return run_case(c, binary, root, out, args.timeout, **over_wire)
                except Exception as e:
                    return dict(case_id=c.id, family=c.family, selected=1, executed=False,
                                reference_valid=False, outcome="HARNESS_ERROR", reason=repr(e))
            futures = {c.id: pool.submit(execute, c) for c in dispatch}
            for i, c in enumerate(cases, 1):
                record = futures[c.id].result()
                log.write(json.dumps(record) + "\n"); log.flush()
                f = families[record["family"]]
                f.update({"selected": 1, "reference_valid": int(record["reference_valid"]),
                          "executed": int(record["executed"]), record["outcome"]: 1})
                if human:
                    records.append({key: record[key] for key in ("case_id", "outcome", "reason", "executed")})
                elif i % 250 == 0:
                    print(f"{i}/{len(cases)} cases accounted", file=sys.stderr, flush=True)
    finally:
        if batch_pool is not None:
            batch_pool.close()
        if server:
            server.stop()
        if restart_server:
            restart_server.stop()
    summary = dict(transport="embedded API; protocol and multi-session cases over the wire" if (server or restart_server)
                             else "embedded API, no wire", binary=str(binary),
                   binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                   elapsed_seconds=round(time.monotonic() - start, 2), invalid_files=len(corpus.invalid),
                   selected=len(cases), families=dict(families),
                   reference="existing recorded PG18 files; no live oracle verification or rerecord")
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    if human:
        _print_summary(summary, records, results, baseline_path, baseline)
    else:
        print(json.dumps(summary, indent=2))
    return 0 if all(f["PASS"] == f["selected"] for f in families.values()) else 1

if __name__ == "__main__":
    raise SystemExit(main())
