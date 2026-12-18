"""Local evidence must distinguish skips, passes and real child-process failures."""
import json
import sys


from pgarbor_harness import receipt as r


def test_real_failure():
    child = r.run_command([sys.executable, "-c", "print('1 failed in 0.01s'); exit(1)"], r.REPO_ROOT)
    assert child.returncode == 1
    counts = r.parse_counts("harness", child.output)
    assert r.classify("harness", child.returncode, counts) == "failed"


def test_skips():
    counts = r.parse_counts("harness", "1 xfailed, 2 skipped in 0.03s")
    assert counts == dict(passed=0, failed=0, skipped=3)
    assert r.classify("harness", 0, counts) == "skipped"
    assert r.classify("rust", 101, None) == "error"


def test_receipt_is_scoped_to_command_and_revision(tmp_path):
    calls = []
    head = "a" * 40

    def runner(argv, cwd):
        if argv[0] == "git":
            return r.RunResult(0, head if argv[1] == "rev-parse" else "")
        calls.append(argv)
        return r.RunResult(0, "test result: ok. 2 passed; 0 failed; 1 ignored;")

    def run(package):
        return r.make_receipt("rust", ["-p", package], out_dir=tmp_path, runner=runner)

    path, rec, reused = run("one")
    assert not reused and json.loads(path.read_text()) == rec
    assert rec["counts"] == dict(passed=2, failed=0, skipped=1)
    assert rec["revision"] == head and rec["duration_seconds"] >= 0
    assert run("one")[2] and len(calls) == 1
    assert not run("two")[2]
    head = "b" * 40
    assert not run("one")[2] and len(calls) == 3


CARGO_FAILING = """\
     Running unittests src/lib.rs (target/debug/deps/pgarbor_exec-0123456789abcdef)
running 3 tests
test scan::tests::ok ... ok
test scan::tests::flaky_order ... FAILED
test scan::tests::ignored ... ignored

failures:

---- scan::tests::flaky_order stdout ----
Running a sub-process
test leaked::from_output ... FAILED
SECRET_TOKEN=hunter2

failures:
    scan::tests::flaky_order

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s

   Doc-tests pgarbor_core
running 1 test
test src/lib.rs - parse (line 12) ... FAILED

failures:

failures:
    src/lib.rs - parse (line 12)

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
"""

PYTEST_FAILING = """\
tests/test_a.py F.
FAILED tests/test_printed.py::not_a_summary - printed by a test
=========================== short test summary info ============================
FAILED tests/test_a.py::test_flaky[case-1] - AssertionError: SECRET_TOKEN=hunter2
ERROR tests/test_b.py - ImportError: boom
FAILED tests/test_a.py::test_bad[$(id)] - nope
FAILED tests/test_c.py::test_slow - AssertionError: finished in 2s
========================= 3 failed, 1 passed, 1 error in 0.10s =========================
"""


def test_failing_names_are_kept_and_sanitized():
    assert r.failed_tests("rust", CARGO_FAILING) == (
        ["scan::tests::flaky_order", "src/lib.rs - parse (line 12)"], 0)
    assert r.failed_tests("harness", PYTEST_FAILING) == (
        ["tests/test_a.py::test_flaky", "tests/test_b.py", "tests/test_a.py::test_bad", "tests/test_c.py::test_slow"], 0)
    many = "failures:\n" + "".join(f"    t{i}\n" for i in range(r.MAX_FAILED_NAMES + 3))
    names, omitted = r.failed_tests("rust", many + "\ntest result: FAILED. 0 passed; 28 failed;")
    assert len(names) == r.MAX_FAILED_NAMES and omitted == 3
    assert r.failed_tests("rust", "test result: ok. 1 passed; 0 failed; 0 ignored;") == ([], 0)


def test_cargo_nocapture_output_neither_hides_nor_fakes_names():
    head = "     Running unittests src/lib.rs (target/debug/deps/pgarbor_exec-0123456789abcdef)\n"
    tail = "\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
    split = head + "running 1 test\ntest scan::flaky ... about to fail\nFAILED\n\nfailures:\n    scan::flaky\n"
    assert r.failed_tests("rust", split + tail) == (["scan::flaky"], 0)
    printed = head + "Running tokenAbC123\ntest fake_name ... FAILED\ntest real::t ... FAILED\n"
    names = r.failed_tests("rust", printed + "\nfailures:\n    real::t\n" + tail)
    assert names == (["real::t"], 0)


def test_unnamed_failures_are_counted_as_omitted(tmp_path):
    def runner(argv, cwd):
        if argv[0] == "git":
            return r.RunResult(0, "d" * 40 if argv[1] == "rev-parse" else "")
        return r.RunResult(101, "test result: FAILED. 3 passed; 2 failed; 0 ignored;")

    rec = r.make_receipt("rust", out_dir=tmp_path, runner=runner)[1]
    assert rec["failed_tests"] == [] and rec["failed_tests_omitted"] == 2


def test_passing_rerun_keeps_failed_evidence(tmp_path):
    outputs = {"rust": [CARGO_FAILING, "test result: ok. 2 passed; 0 failed; 1 ignored;"],
               "harness": [PYTEST_FAILING, "3 passed in 0.10s"]}

    def runner(argv, cwd):
        if argv[0] == "git":
            return r.RunResult(0, "c" * 40 if argv[1] == "rev-parse" else "")
        suite = "rust" if argv[0] == "cargo" else "harness"
        out = outputs[suite].pop(0)
        return r.RunResult(0 if "passed in" in out or "test result: ok" in out else 1, out)

    for suite in ("rust", "harness"):
        first, rec, _ = r.make_receipt(suite, out_dir=tmp_path / "a", runner=runner)
        saved = first.read_text()
        assert rec["outcome"] == "failed" and rec["failed_tests"]
        assert "case-1" not in saved and "$(id)" not in saved
        assert "hunter2" not in saved and "printed by a test" not in saved
        assert "leaked" not in saved and "not_a_summary" not in saved and "sub-process" not in saved
        # Same command and revision: reused, never rerun or overwritten.
        assert r.make_receipt(suite, out_dir=tmp_path / "a", runner=runner)[1] == rec
        rerun, passed, reused = r.make_receipt(suite, out_dir=tmp_path / "b", runner=runner)
        assert not reused and passed["outcome"] == "passed" and passed["failed_tests"] == []
        assert rerun != first and first.read_text() == saved
        assert not outputs[suite]


def test_captured_summary_blocks_are_not_failure_names():
    cargo = CARGO_FAILING.replace("SECRET_TOKEN=hunter2", (
        "failures:\n    leakable_token123\n\n"
        "test result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
        "     Running private_message"
    ))
    pytest = (
        "================ short test summary info ================\n"
        "FAILED tests/test_hidden.py::leakable_token123 - message\n"
        "1 failed in 0.10s\n" + PYTEST_FAILING
    )
    assert r.failed_tests("rust", cargo) == r.failed_tests("rust", CARGO_FAILING)
    assert r.failed_tests("harness", pytest) == r.failed_tests("harness", PYTEST_FAILING)


def test_cargo_target_header_and_test_count_inside_capture_are_not_names():
    output = CARGO_FAILING.replace("SECRET_TOKEN=hunter2", (
        "failures:\n    private_case\n\n"
        "test result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
        "     Running private_target\n\nrunning 1 test"
    ))
    assert r.failed_tests("rust", output) == (
        ["scan::tests::flaky_order", "src/lib.rs - parse (line 12)"], 0)
    assert r.failed_tests("rust", output.split("   Doc-tests")[0]) == (
        ["scan::tests::flaky_order"], 0)


def test_uncaptured_receipts_omit_names(tmp_path, monkeypatch):
    def runner(argv, cwd):
        if argv[0] == "git":
            return r.RunResult(0, "e" * 40 if argv[1] == "rev-parse" else "")
        return r.RunResult(1, CARGO_FAILING if argv[0] == "cargo" else PYTEST_FAILING)

    for suite, flags in (("rust", ["--", "--nocapture"]), ("harness", ["-s"]),
                         ("harness", ["--capture=no"]), ("rust", ["--", "--no-capture"])):
        rec = r.make_receipt(suite, flags, out_dir=tmp_path, runner=runner)[1]
        assert rec["failed_tests"] == []
        assert rec["failed_tests_omitted"] == rec["counts"]["failed"] > 0
    monkeypatch.setenv("RUST_TEST_NOCAPTURE", "1")
    rec = r.make_receipt("rust", out_dir=tmp_path, runner=runner)[1]
    assert rec["failed_tests"] == [] and rec["failed_tests_omitted"] == 2
