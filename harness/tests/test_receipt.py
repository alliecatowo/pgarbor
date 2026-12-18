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
