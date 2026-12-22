"""The socket-free transport must retain strict comparison and execution accounting."""
import json
from pathlib import Path
from types import SimpleNamespace
import subprocess
import pytest
from pgarbor_harness.cases.model import Case, Step
from pgarbor_harness.model import CaseResult, ColumnDesc, StatementResult, StepObservation, Transcript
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


def test_async_runs_over_the_wire_when_a_server_is_available(tmp_path, monkeypatch):
    case, _, out = fixture(tmp_path, monkeypatch); case.steps[0].is_async = True
    ran = []
    def over_wire(case, server, expected_root, out_dir, reruns, timeout):
        ran.append((server, timeout))
        return CaseResult(case.id, case.family, embedded.Outcome.MISMATCH)
    monkeypatch.setattr(embedded, "run_over_wire", over_wire)
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1, server="live")
    assert ran == [("live", 1)] and result["outcome"] == "MISMATCH"
    assert result["executed"] and result["transport"] == "server"


def test_sync_multiple_sessions_require_wire(tmp_path, monkeypatch):
    case, _, out = fixture(tmp_path, monkeypatch)
    case.steps.append(Step(1, "sql", "b", {"sql": "SELECT 2"}))
    monkeypatch.setattr(embedded.subprocess, "run", lambda *a, **kw: pytest.fail("launched embedded process"))
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert result["outcome"] == "BLOCKED" and result["reason"] == "embedded_multi_session"
    called = []

    def over_wire(case, server, expected_root, out_dir, reruns, timeout):
        called.append((server, timeout))
        return CaseResult(case.id, case.family, embedded.Outcome.PASS)

    monkeypatch.setattr(embedded, "run_over_wire", over_wire)
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1, server="live")
    assert called == [("live", 1)] and result["outcome"] == "PASS"
    assert result["transport"] == "server" and result["executed"]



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


def test_malformed_bridge_protocol_responses_remain_harness_error(tmp_path, monkeypatch):
    case, _, out = fixture(tmp_path, monkeypatch)
    for payload in [
        "not-json",
        "[]",
        "{}",
        json.dumps({"transcript": {"case_id": "smoke.value"}}),
    ]:
        monkeypatch.setattr(
            embedded.subprocess,
            "run",
            lambda *a, payload=payload, **kw: SimpleNamespace(returncode=0, stdout=payload, stderr=""),
        )
        result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
        assert result["outcome"] == "HARNESS_ERROR"
        assert result["reason"] == "embedded_protocol_error"
        assert result["executed"] is False
        assert "bridge_error" in result


def test_malformed_nested_bridge_transcripts_remain_harness_error(tmp_path, monkeypatch):
    case, ref, out = fixture(tmp_path, monkeypatch)

    def make_bad(mutator):
        doc = ref.to_json()
        doc["endpoint"] = "target"
        mutator(doc)
        return json.dumps({"transcript": doc})

    payloads = [
        make_bad(lambda d: d["steps"][0].update(results=[{"kind": "error", "error": "oops"}])),
        make_bad(lambda d: d["steps"][0].update(results=[{"kind": "error", "error": {}}])),
        make_bad(
            lambda d: d["steps"][0].update(
                results=[{"kind": "error", "error": {"sqlstate": "0A000"}}]
            )
        ),
        make_bad(lambda d: d["steps"][0].update(results=[{"kind": "error", "error": None}])),
        make_bad(
            lambda d: d["steps"][0]["results"][0].update(
                error={"severity": "ERROR", "sqlstate": "0A000", "message": "x"}
            )
        ),
        make_bad(lambda d: d.update(case_id="smoke.other")),
        make_bad(lambda d: d.update(endpoint="reference")),
        make_bad(lambda d: d["steps"][0]["results"][0].update(kind="bogus")),
        make_bad(lambda d: d["steps"][0].update(txn_status="X")),
        make_bad(lambda d: d["steps"][0]["results"][0].update(rows="not-rows")),
        make_bad(lambda d: d["steps"][0]["results"][0].update(param_type_oids="bad")),
        make_bad(lambda d: d["steps"][0]["results"][0].update(param_type_oids=[True])),
        make_bad(lambda d: d["steps"][0]["results"][0].update(command_tag=123)),
        make_bad(
            lambda d: d["steps"][0]["results"][0].update(
                columns=[{"name": 123, "type_oid": 23}]
            )
        ),
    ]
    for payload in payloads:
        monkeypatch.setattr(
            embedded.subprocess,
            "run",
            lambda *a, payload=payload, **kw: SimpleNamespace(
                returncode=0, stdout=payload, stderr=""
            ),
        )
        result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
        assert result["outcome"] == "HARNESS_ERROR"
        assert result["reason"] == "embedded_protocol_error"
        assert result["executed"] is False
        assert "bridge_error" in result


def test_malformed_coercions_alignment_and_nonstandard_json_cannot_false_pass(
    tmp_path, monkeypatch
):
    case, ref, out = fixture(tmp_path, monkeypatch)

    def make_bad(mutator):
        doc = ref.to_json()
        doc["endpoint"] = "target"
        mutator(doc)
        return json.dumps({"transcript": doc}).encode("utf-8")

    payloads = [
        make_bad(lambda d: d.pop("steps")),
        make_bad(lambda d: d.pop("setup")),
        make_bad(lambda d: d.update(steps=[])),
        make_bad(lambda d: d["steps"].append(dict(d["steps"][0], index=1))),
        make_bad(lambda d: d["steps"][0].update(index=1)),
        make_bad(lambda d: d["steps"][0].update(index=False)),
        make_bad(lambda d: d["steps"][0].update(session="b")),
        make_bad(lambda d: d["steps"][0].update(kind="reconnect")),
        make_bad(lambda d: d["steps"][0].update(elapsed_ms=True)),
        make_bad(lambda d: d["steps"][0].update(timed_out="false")),
        make_bad(lambda d: d["steps"][0].update(timed_out=0)),
        make_bad(lambda d: d["steps"][0].update(connection_lost=0)),
        make_bad(lambda d: d["steps"][0].update(blocked_observed=1)),
        make_bad(lambda d: d["steps"][0]["results"][0]["columns"][0].update(type_oid="26")),
        make_bad(lambda d: d["steps"][0]["results"][0]["columns"][0].update(type_oid=True)),
        make_bad(lambda d: d["steps"][0]["results"][0]["columns"][0].update(format=False)),
        make_bad(lambda d: d["steps"][0]["results"][0]["columns"][0].update(table_oid=0.0)),
        make_bad(lambda d: d["steps"][0]["results"][0].update(error={})),
        make_bad(
            lambda d: d["steps"][0].update(
                results=[{"kind": "command", "command_tag": "SELECT 1", "rows": [["1"]]}]
            )
        ),
        make_bad(
            lambda d: d["steps"][0].update(
                results=[
                    {
                        "kind": "empty",
                        "columns": [{"name": "x", "type_oid": 23}],
                        "rows": [],
                    }
                ]
            )
        ),
        make_bad(lambda d: d["steps"][0].update(results=[{"kind": "empty", "command_tag": "SET"}])),
        make_bad(lambda d: d["steps"][0]["results"][0].update(rows=[[{"hex": "AA"}]])),
        make_bad(lambda d: d["steps"][0]["results"][0].update(rows=[[{"hex": "0a "}]])),
        make_bad(lambda d: d["steps"][0]["results"][0].update(rows=[[{"hex": "abc"}]])),
        make_bad(lambda d: d["steps"][0].update(blocked_observed="__NAN__")).replace(
            b'"__NAN__"', b"NaN"
        ),
        b"\xff\xfe",
    ]
    for payload in payloads:
        monkeypatch.setattr(
            embedded.subprocess,
            "run",
            lambda *a, payload=payload, **kw: SimpleNamespace(
                returncode=0, stdout=payload, stderr=b""
            ),
        )
        result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
        assert result["outcome"] == "HARNESS_ERROR"
        assert result["reason"] == "embedded_protocol_error"
        assert result["executed"] is False
        assert result["reference_valid"] is True
        assert "bridge_error" in result

    with_err = ref.to_json()
    with_err["endpoint"] = "target"
    with_err["steps"][0]["harness_error"] = "bridge step failed"
    monkeypatch.setattr(
        embedded.subprocess,
        "run",
        lambda *a, **kw: SimpleNamespace(
            returncode=0,
            stdout=json.dumps({"transcript": with_err}).encode("utf-8"),
            stderr=b"",
        ),
    )
    res_step_err = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert res_step_err["outcome"] == "HARNESS_ERROR"
    assert res_step_err["executed"] is False


def test_error_result_may_keep_rows_received_before_the_error(tmp_path, monkeypatch):
    case, ref, out = fixture(tmp_path, monkeypatch)
    observed = ref.to_json(); observed["endpoint"] = "target"
    observed["steps"][0]["results"][0].update(
        kind="error", command_tag=None,
        error={"severity": "ERROR", "sqlstate": "22012", "message": "division by zero"})
    respond(monkeypatch, {"transcript": observed})
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert result["outcome"] == "MISMATCH" and result["executed"]


def test_deeply_nested_bridge_output_is_a_protocol_error(tmp_path, monkeypatch):
    case, _, out = fixture(tmp_path, monkeypatch)
    monkeypatch.setattr(embedded.subprocess, "run", lambda *a, **kw:
        SimpleNamespace(returncode=0, stdout="[" * 100_000, stderr=""))
    result = embedded.run_case(case, Path("binary"), tmp_path, out, 1)
    assert result["outcome"] == "HARNESS_ERROR" and result["reason"] == "embedded_protocol_error"


@pytest.fixture
def campaign(tmp_path, monkeypatch):
    monkeypatch.delenv("PGARBOR_CHECK_BASELINE", raising=False)
    case, reference, _ = fixture(tmp_path, monkeypatch)
    path = embedded.expected_path(tmp_path / "tests/expected", case.id)
    monkeypatch.setattr(embedded, "expected_path", lambda *_: path)
    monkeypatch.setattr(embedded, "load_corpus",
                        lambda *_: SimpleNamespace(cases=[case], invalid=[]))
    import resource
    monkeypatch.setattr(resource, "setrlimit", lambda *_: None)
    binary = tmp_path / "embedded_case"
    binary.touch()
    out = tmp_path / "campaign"
    return case, reference.to_json(), out, ["--binary", str(binary), "--out", str(out)]


@pytest.mark.parametrize("via_environment", [False, True])
def test_cli_failed_comparison_reports_delta_and_regression(
    campaign, tmp_path, monkeypatch, capsys, via_environment
):
    case, observed, out, args = campaign
    observed["endpoint"] = "target"
    observed["steps"][0]["results"][0]["rows"] = [["30000"]]
    respond(monkeypatch, {"transcript": observed})
    baseline = tmp_path / "prior.jsonl"
    baseline.write_text("\n".join(json.dumps({"case_id": cid, "outcome": "PASS"})
                                  for cid in (case.id, "other.case")) + "\n")
    if via_environment:
        monkeypatch.setenv("PGARBOR_CHECK_BASELINE", str(baseline))
    else:
        args += ["--baseline", str(baseline)]
    assert embedded.main(args) == 1
    stdout = capsys.readouterr().out
    assert "0/1 passed, 1 non-PASS, 1 executed" in stdout
    assert "Delta (1/1 cases in both): PASS -1, MISMATCH +1" in stdout
    assert f"Regressions (PASS to non-PASS): 1 ({case.id})" in stdout
    assert "Severe: CRASH 0" in stdout
    assert f"First executed non-PASS SQL cases: {case.id}" in stdout
    assert f"Results: {out / 'results.jsonl'}" in stdout
    assert json.loads((out / "results.jsonl").read_text())["outcome"] == "MISMATCH"


@pytest.mark.parametrize("flags", [[], ["--json"]])
def test_cli_success_keeps_legacy_json(campaign, flags, monkeypatch, capsys):
    _, observed, out, args = campaign
    observed["endpoint"] = "target"
    respond(monkeypatch, {"transcript": observed})
    assert embedded.main([*args, *flags]) == 0
    summary = json.loads(capsys.readouterr().out)
    assert summary == json.loads((out / "summary.json").read_text())
    assert summary["families"]["smoke"]["PASS"] == summary["selected"] == 1


def test_cli_empty_selection_keeps_usage_error(campaign, capsys):
    _, _, out, args = campaign
    with pytest.raises(SystemExit) as error:
        embedded.main([*args, "--family", "missing", "--summary"])
    assert error.value.code == 2
    captured = capsys.readouterr()
    assert "selection is empty" in captured.err
    assert captured.out == ""
    assert not (out / "results.jsonl").exists()


@pytest.mark.parametrize(
    ("reason", "crash_counts"),
    [("embedded_exit:-6", "1 process exits, 0 XX000"),
     ("crash:internal_error", "0 process exits, 1 XX000")],
)
def test_cli_distinguishes_severe_crash_reasons(campaign, monkeypatch, capsys, reason, crash_counts):
    case, _, _, args = campaign
    monkeypatch.setattr(embedded, "run_case", lambda *_: {
        "case_id": case.id, "family": case.family, "outcome": "CRASH",
        "reason": reason, "selected": 1, "reference_valid": True, "executed": True,
    })
    assert embedded.main([*args, "--summary"]) == 1
    assert f"Severe: CRASH 1 ({crash_counts})" in capsys.readouterr().out


def test_cli_mixed_ledger_keeps_executed_failures_and_offsetting_changes_visible(
    campaign, tmp_path, monkeypatch, capsys
):
    _, _, _, args = campaign
    outcomes = {f"smoke.blocked-{index}": "BLOCKED" for index in range(4)}
    outcomes.update({"smoke.quarantined": "INVALID_CASE",
                     "smoke.regressed": "MISMATCH", "smoke.fixed": "PASS"})
    cases = [SimpleNamespace(id=case_id) for case_id in outcomes]
    monkeypatch.setattr(embedded, "load_corpus",
                        lambda *_: SimpleNamespace(cases=cases, invalid=[]))

    def run_case(case, *_):
        outcome = outcomes[case.id]
        executed = outcome in {"PASS", "MISMATCH"}
        return dict(case_id=case.id, family="smoke", outcome=outcome, reason="",
                    selected=1, executed=executed, reference_valid=executed)

    monkeypatch.setattr(embedded, "run_case", run_case)
    prior = dict(outcomes, **{"smoke.regressed": "PASS", "smoke.fixed": "MISMATCH"})
    baseline = tmp_path / "prior.jsonl"
    baseline.write_text("".join(json.dumps({"case_id": case_id, "outcome": outcome}) + "\n"
                                for case_id, outcome in prior.items()))
    assert embedded.main([*args, "--baseline", str(baseline)]) == 1
    stdout = capsys.readouterr().out
    assert "1/7 passed, 6 non-PASS, 2 executed" in stdout
    assert "BLOCKED 4" in stdout and "INVALID_CASE 1" in stdout
    assert "Delta (7/7 cases in both): outcome totals unchanged, 2 case(s) changed outcome" in stdout
    assert "Regressions (PASS to non-PASS): 1 (smoke.regressed)" in stdout
    assert "First executed non-PASS SQL cases: smoke.regressed\n" in stdout


def test_embedded_campaign_does_not_start_unused_server(campaign, monkeypatch):
    _, observed, out, args = campaign
    binary = Path(args[1]).parent / "examples" / "embedded_case"
    binary.parent.mkdir()
    binary.touch()
    args[1] = str(binary)
    server = binary.parent.parent / "pgarbor"
    server.touch()
    observed["endpoint"] = "target"
    respond(monkeypatch, {"transcript": observed})
    monkeypatch.setattr(embedded, "PgarborTarget", lambda *a, **kw: pytest.fail("unexpected wire server"))
    assert embedded.main(args) == 0


def test_bad_server_only_fails_wire_cases(campaign, monkeypatch):
    from copy import deepcopy

    case, observed, out, args = campaign
    binary = Path(args[1]).parent / "examples" / "embedded_case"
    binary.parent.mkdir()
    binary.touch()
    args[1] = str(binary)
    server = binary.parent.parent / "pgarbor"
    server.touch()
    server.chmod(0o600)
    wire_case = deepcopy(case)
    wire_case.id = "smoke.wire"
    wire_case.steps[0].is_async = True
    monkeypatch.setattr(embedded, "load_corpus", lambda *_: SimpleNamespace(cases=[case, wire_case], invalid=[]))
    observed["endpoint"] = "target"
    respond(monkeypatch, {"transcript": observed})

    assert embedded.main(args) == 1
    results = [json.loads(line) for line in (out / "results.jsonl").read_text().splitlines()]
    assert results[0]["outcome"] == "PASS"
    assert results[1]["outcome"] == "HARNESS_ERROR"
    assert results[1]["reason"] == "server_start_failed"
    assert results[1]["transport"] == "server"


def test_campaign_stops_wire_target_when_results_log_cannot_open(campaign, monkeypatch):
    case, _, out, args = campaign
    case.steps[0].is_async = True
    binary = Path(args[1]).parent / "examples" / "embedded_case"
    binary.parent.mkdir()
    binary.touch()
    args[1] = str(binary)
    (binary.parent.parent / "pgarbor").touch()
    called = []

    def start():
        called.append("start")
        (out / "results.jsonl").mkdir()

    fake = SimpleNamespace(start=start, stop=lambda: called.append("stop"))
    monkeypatch.setattr(embedded, "PgarborTarget", lambda *a, **kw: fake)
    with pytest.raises(IsADirectoryError):
        embedded.main(args)
    assert called == ["start", "stop"]
