"""The socket-free transport must retain strict comparison and execution accounting."""
from pathlib import Path
from types import SimpleNamespace
import subprocess
from pgarbor_harness.cases.model import Case, Step
from pgarbor_harness.model import ColumnDesc, StatementResult, StepObservation, Transcript
from pgarbor_harness.runner import embedded


def fixture(tmp_path, monkeypatch):
    case = Case(id="smoke.value", title="value", family="smoke", feature_ids=[],
                steps=[Step(0, "sql", "a", {"sql": "SELECT 20000::oid"})], sha256="case-hash")
    ref = Transcript(case_id=case.id, endpoint="reference", steps=[
        StepObservation(0, "a", "sql", results=[StatementResult("rows", [ColumnDesc("oid", 26)],
                         [["20000"]], "SELECT 1")], txn_status="I")])
    file = embedded.expected_path(tmp_path / "tests/expected", case.id)
    file.parent.mkdir(parents=True); file.write_text("{}")
    monkeypatch.setattr(embedded.ExpectedFile, "load", lambda p: SimpleNamespace(
        case_sha256=case.sha256, transcript=ref))
    out = tmp_path / "out"
    (out / "transcripts").mkdir(parents=True); (out / "errors").mkdir()
    return case, ref, out


def test_wrong_oid_literal_cannot_pass(tmp_path, monkeypatch):
    import json
    case, ref, out = fixture(tmp_path, monkeypatch)
    observed = ref.to_json(); observed["endpoint"] = "target"
    observed["steps"][0]["results"][0]["rows"] = [["30000"]]
    monkeypatch.setattr(embedded.subprocess, "run", lambda *a, **kw:
        SimpleNamespace(returncode=0, stdout=json.dumps({"transcript": observed}), stderr=""))
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert result["outcome"] == "MISMATCH" and result["executed"]


def test_async_is_blocked_before_process_launch(tmp_path, monkeypatch):
    case, _, out = fixture(tmp_path, monkeypatch); case.steps[0].is_async = True
    monkeypatch.setattr(embedded.subprocess, "run", lambda *a, **kw: (_ for _ in ()).throw(AssertionError("launched")))
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert result["outcome"] == "BLOCKED" and not result["executed"]


def test_timeout_never_counts_as_pass(tmp_path, monkeypatch):
    case, _, out = fixture(tmp_path, monkeypatch)
    def timeout(*a, **kw):
        raise subprocess.TimeoutExpired(a[0], kw["timeout"])
    monkeypatch.setattr(embedded.subprocess, "run", timeout)
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert result["outcome"] == "HANG" and result["executed"]


TYP25 = {"severity": "ERROR", "sqlstate": "0A000",
         "message": 'time zone "Europe/London" is not supported by PGArbor yet',
         "detail": "pgarbor-unimplemented: TYP-25"}


def respond(monkeypatch, payload):
    import json
    monkeypatch.setattr(embedded.subprocess, "run", lambda *a, **kw:
        SimpleNamespace(returncode=0, stdout=json.dumps(payload), stderr=""))


def test_typ25_output_error_is_unsupported_not_harness_error(tmp_path, monkeypatch):
    # Issue #16: the bridge now reports an output-function 0A000 as that statement's error.
    case, ref, out = fixture(tmp_path, monkeypatch)
    observed = ref.to_json(); observed["endpoint"] = "target"
    observed["steps"][0]["results"] = [{"kind": "error", "columns": [], "rows": [],
                                        "command_tag": None, "error": TYP25}]
    respond(monkeypatch, {"transcript": observed})
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert result["outcome"] == "UNSUPPORTED" and result["executed"]
    assert result["signature"]["sqlstate"] == "0A000"
    assert result["signature"]["unimplemented_lease"] == "TYP-25"


def test_bridge_failure_stays_harness_error_even_with_0a000(tmp_path, monkeypatch):
    # A whole-run bridge failure is infrastructure: no transcript, never PASS or UNSUPPORTED.
    case, _, out = fixture(tmp_path, monkeypatch)
    for bridge_error in ("expected value at line 1 column 1",
                         dict(TYP25, message="embedded bridge step kind is not supported by PGArbor yet",
                              detail="pgarbor-unimplemented: CLI-10")):
        respond(monkeypatch, {"bridge_error": bridge_error})
        result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
        assert result["outcome"] == "HARNESS_ERROR" and not result["executed"]
        assert result["reason"] == "embedded_transport_error"


def test_timeout_retains_elapsed_and_timeout(tmp_path, monkeypatch):
    # Issue #43: a HANG must keep its elapsed time and the timeout it ran under.
    case, _, out = fixture(tmp_path, monkeypatch)
    seen = {}
    def timeout(*a, **kw):
        seen["timeout"] = kw["timeout"]
        raise subprocess.TimeoutExpired(a[0], kw["timeout"])
    monkeypatch.setattr(embedded.subprocess, "run", timeout)
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 5)
    assert seen["timeout"] == 5 and result["timeout_seconds"] == 5
    assert result["outcome"] == "HANG" and result["duration_ms"] >= 0


def retry_setup(tmp_path, monkeypatch, original_records):
    import json
    case = SimpleNamespace(id="smoke.slow", family="smoke")
    monkeypatch.setattr(embedded, "load_corpus", lambda *a: SimpleNamespace(cases=[case], invalid=[]))
    calls = []
    def fake_run_case(c, binary, root, out, timeout):
        calls.append((c.id, timeout))
        return dict(case_id=c.id, family=c.family, selected=1, reference_valid=True,
                    executed=True, outcome="PASS",
                    reason="", duration_ms=12000, timeout_seconds=timeout)
    monkeypatch.setattr(embedded, "run_case", fake_run_case)
    original = tmp_path / "orig"; original.mkdir()
    text = "".join(json.dumps(r) + "\n" for r in original_records)
    (original / "results.jsonl").write_text(text)
    binary = tmp_path / "bin"; binary.write_bytes(b"x")
    return original, binary, text, calls


HANG_RECORD = {"case_id": "smoke.slow", "family": "smoke", "executed": True, "outcome": "HANG",
               "reason": "embedded_process_timeout", "duration_ms": 5003, "timeout_seconds": 5}


def test_retry_keeps_original_and_records_both(tmp_path, monkeypatch):
    import json
    original, binary, text, calls = retry_setup(tmp_path, monkeypatch, [HANG_RECORD])
    rc = embedded.main(["retry", "--binary", str(binary), "--original", str(original),
                        "--out", str(tmp_path / "retry"), "--case", "smoke.slow"])
    assert rc == 0 and calls == [("smoke.slow", 60)]
    assert (original / "results.jsonl").read_text() == text  # original untouched
    [rec] = [json.loads(l) for l in (tmp_path / "retry/retry.jsonl").read_text().splitlines()]
    assert rec["diagnostic_retry"] is True
    assert rec["original"] == {"outcome": "HANG", "reason": "embedded_process_timeout",
                               "duration_ms": 5003, "timeout_seconds": 5}
    assert rec["retry"]["outcome"] == "PASS" and rec["retry"]["timeout_seconds"] == 60


def test_retry_identifies_bad_record_before_execution(tmp_path, monkeypatch, capsys):
    import pytest
    orig, binary, _, calls = retry_setup(tmp_path, monkeypatch, [HANG_RECORD, {}])
    with pytest.raises(SystemExit):
        embedded.main(["retry", "--binary", str(binary), "--original", str(orig),
                       "--out", str(tmp_path / "retry"), "--case", "smoke.slow"])
    assert "line 2" in capsys.readouterr().err
    assert not calls


def test_retry_rejects_unbounded_or_unknown_selection(tmp_path, monkeypatch):
    import pytest
    original, binary, _, calls = retry_setup(tmp_path, monkeypatch, [HANG_RECORD])
    base = ["retry", "--binary", str(binary), "--original", str(original)]
    bad = [["--out", str(tmp_path / "a"), "--case", "smoke.slow", "--timeout", "0"],
           ["--out", str(tmp_path / "b"), "--case", "smoke.slow", "--timeout", "inf"],
           ["--out", str(tmp_path / "c"), "--case", "smoke.slow", "--timeout", "nan"],
           ["--out", str(tmp_path / "d"), "--case", "smoke.slow",
            "--timeout", str(embedded.MAX_RETRY_TIMEOUT + 1)],
           ["--out", str(tmp_path / "e"), "--case", "other.case"],
           ["--out", str(original), "--case", "smoke.slow"],
           ["--out", str(tmp_path / "f")] + [x for i in range(embedded.MAX_RETRY_CASES + 1)
                                             for x in ("--case", f"c{i}")]]
    for extra in bad:
        with pytest.raises(SystemExit):
            embedded.main(base + extra)
    assert calls == []


def test_default_campaign_timeout_is_unchanged(tmp_path, monkeypatch):
    _, binary, _, calls = retry_setup(tmp_path, monkeypatch, [])
    rc = embedded.main(["--binary", str(binary), "--out", str(tmp_path / "run")])
    assert rc == 0 and calls == [("smoke.slow", 5)]


def test_process_abort_retains_stderr(tmp_path, monkeypatch):
    case, _, out = fixture(tmp_path, monkeypatch)
    monkeypatch.setattr(embedded.subprocess, "run", lambda *a, **kw:
        SimpleNamespace(returncode=-6, stdout="", stderr="stack overflow"))
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert result["outcome"] == "CRASH"
    assert (out / "errors" / (case.id + ".stderr")).read_text() == "stack overflow"
