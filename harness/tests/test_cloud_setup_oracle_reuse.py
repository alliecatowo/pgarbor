"""oracle_container in scripts/cloud-setup.sh must not reuse a stale running container.

The oracle-fixture config block and the function are extracted from the script and run
against a fake container runtime (a shell script on disk), so no docker/podman or network
is needed. Uses unittest only, so it runs with or without pytest.
"""

import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "cloud-setup.sh"
IMAGE = "docker.io/library/postgres@sha256:" + "a" * 64
OTHER = "docker.io/library/postgres@sha256:" + "b" * 64
NAME = "pgarbor-harness-pg18"  # port 54319

FAKE_RT = r"""#!/usr/bin/env bash
echo "$*" >> "$FAKE_LOG"
case "$1" in
  inspect)
    case "$3" in
      *State.Running*) [ -n "$FAKE_RUNNING" ] && echo true || echo false ;;
      *) echo "$FAKE_IDENT" ;;
    esac ;;
  exec) case "$*" in *server_version*) echo 18.6 ;; esac ;;
esac
exit 0
"""


@unittest.skipIf(shutil.which("bash") is None, "bash missing")
class OracleReuseTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = SCRIPT.read_text()
        blk = re.search(r"^# BEGIN oracle-fixture.*?^# END oracle-fixture\n", cls.text, re.S | re.M)
        fn = re.search(r"^oracle_container\(\) \{.*?^\}\n", cls.text, re.S | re.M)
        assert blk and fn, "oracle-fixture block or oracle_container missing in cloud-setup.sh"
        cls.block, cls.fn = blk.group(0), fn.group(0)

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)
        self.rt = self.tmp / "fakert"
        self.rt.write_text(FAKE_RT)
        self.rt.chmod(0o755)

    def run_fn(self, running, ident, override="", prestatus=""):
        """Returns (completed process, runtime call log). Runs under set -euo pipefail."""
        log = self.tmp / "log"
        log.write_text("")
        driver = (
            "set -euo pipefail\n"
            f'RT={self.rt}; PG_IMAGE="{IMAGE}"; PG_PASS=x\n{self.block}\n{override}\n{self.fn}\n'
            f'ORACLE_STATUS="{prestatus}"\n'
            'echo "FLAGS=${PG_SERVER_FLAGS[*]}"\n'
            'oracle_container 54319 && rc=0 || rc=$?\n'
            'echo "rc=$rc"; echo "status=[$ORACLE_STATUS]"; echo "reason=[$ORACLE_FAIL_REASON]"\n'
        )
        env = {"PATH": "/usr/bin:/bin", "FAKE_LOG": str(log),
               "FAKE_RUNNING": running, "FAKE_IDENT": ident}
        p = subprocess.run(["bash", "-c", driver], env=env, capture_output=True,
                           text=True, timeout=60)
        self.assertNotIn("command not found", p.stderr)
        return p, log.read_text()

    def fixture_id(self, override=""):
        """Create a container with the fake runtime and read back the label set."""
        _, log = self.run_fn("", "", override)
        m = re.search(r"--label pgarbor\.oracle\.fixture=(\w+)", log)
        self.assertIsNotNone(m, log)
        return m.group(1)

    def assert_untouched(self, log):
        self.assertIsNone(re.search(r"^(rm|run) ", log, re.M), log)

    def test_stale_image_is_refused_without_removal(self):
        fid = self.fixture_id()
        p, log = self.run_fn("1", f"{OTHER}|{fid}")
        self.assertRegex(p.stdout, r"(?m)^rc=1$")
        self.assertIn("does not match the requested fixture", p.stderr)
        self.assert_untouched(log)

    def test_refusal_reason_names_the_remedy_and_clears_stale_status(self):
        fid = self.fixture_id()
        p, _ = self.run_fn("1", f"{OTHER}|{fid}", prestatus="18.6")
        self.assertIn(f"rm -f {NAME}", p.stdout.split("reason=[", 1)[1])
        self.assertIn("status=[]", p.stdout)  # not the previous port's value

    def test_flag_drift_or_missing_label_is_refused(self):
        fid = self.fixture_id()
        for ident in (f"{IMAGE}|{fid[::-1]}x", f"{IMAGE}|", f"{IMAGE}|<no value>"):
            p, log = self.run_fn("1", ident)
            self.assertRegex(p.stdout, r"(?m)^rc=1$", ident)
            self.assert_untouched(log)

    def test_matching_container_is_reused(self):
        fid = self.fixture_id()
        p, log = self.run_fn("1", f"{IMAGE}|{fid}")
        self.assertRegex(p.stdout, r"(?m)^rc=0$")
        self.assertIn("status=[18.6]", p.stdout)
        self.assert_untouched(log)

    def test_missing_container_is_created_with_label(self):
        _, log = self.run_fn("", "")
        self.assertRegex(log, r"(?m)^run .*--label pgarbor\.oracle\.fixture=\w+")

    def test_id_changes_with_every_create_time_setting(self):
        base = self.fixture_id()
        for override in ('PG_SERVER_FLAGS[0]="TimeZone=Asia/Tokyo"',
                         'PG_SERVER_FLAGS+=(extra=1)',
                         'PG_INITDB_ARGS="--locale=C"',
                         'PG_TZ=Asia/Tokyo', 'PG_AUTH_METHOD=md5', 'PG_SHM_SIZE=64m'):
            self.assertNotEqual(base, self.fixture_id(override), override)

    def test_run_flags_come_from_the_same_list_as_the_id(self):
        p, log = self.run_fn("", "")
        flags = re.search(r"^FLAGS=(.*)$", p.stdout, re.M).group(1).split()
        run = next(l for l in log.splitlines() if l.startswith("run "))
        self.assertTrue(run.endswith(IMAGE + " " + " ".join(f"-c {f}" for f in flags)), run)
        self.assertIn("DateStyle=ISO,MDY", flags)
        self.assertIn("-e POSTGRES_INITDB_ARGS=--encoding=UTF8", run)

    def oracle_version_checks(self):
        _, start, body = self.text.partition("check_oracle_version() {")
        self.assertTrue(start, "cloud-setup.sh is missing check_oracle_version")
        checks, end, _ = body.partition("# --- 5.")
        self.assertTrue(end, "cloud-setup.sh is missing the section 5 boundary after version checks")
        return checks

    def test_each_successful_port_reports_its_own_version(self):
        checks = self.oracle_version_checks()
        for runtime in ("fake_runtime", ""):
            for later in ("18.6", "refused"):
                with self.subTest(runtime=runtime, later=later):
                    driver = """
set -euo pipefail
PG_IMAGE=stub PG_WANT=18.6 ORACLE_PORTS="54319 54318"
ok() { :; }
warn() { echo "WARN:$*"; }
fail() { echo "FAIL:$*"; }
fake_runtime() { :; }
oracle_container() {
    ORACLE_STATUS=""
    if [ "$1" = 54319 ]; then ORACLE_STATUS=17.4; return 0; fi
    if [ "$LATER" = refused ]; then return 1; fi
    ORACLE_STATUS="$LATER"
}
oracle_native() { oracle_container "$1"; }
check_oracle_version() {
""" + checks
                    result = subprocess.run(
                        ["bash", "-c", driver], capture_output=True, text=True,
                        env={"PATH": "/usr/bin:/bin", "RT": runtime, "LATER": later},
                        timeout=5, check=True,
                    )
                    self.assertIn("WARN:oracle on 54319 reports '17.4'", result.stdout)
                    self.assertEqual(result.stdout.count("WARN:"), 1)
                    self.assertEqual(result.stdout.count("FAIL:"), int(later == "refused"))

    def run_oracle_loops(self, runtime, statuses):
        """Run the real section-4 loops with oracle_container/oracle_native stubbed per port.

        statuses maps port -> server_version, or "refused" for a failed port. Returns stdout
        lines tagged OK:/WARN:/FAIL: in emission order.
        """
        checks = self.oracle_version_checks()
        driver = """
set -euo pipefail
PG_IMAGE=stub PG_WANT=18.6
ok() { echo "OK:$*"; }
warn() { echo "WARN:$*"; }
fail() { echo "FAIL:$*"; }
fake_runtime() { :; }
oracle_container() {
    local var="STATUS_$1"
    ORACLE_STATUS=""
    if [ "${!var}" = refused ]; then return 1; fi
    ORACLE_STATUS="${!var}"
}
oracle_native() { oracle_container "$1"; }
check_oracle_version() {
""" + checks
        env = {"PATH": "/usr/bin:/bin", "RT": runtime,
               "ORACLE_PORTS": " ".join(statuses)}
        env.update({f"STATUS_{p}": v for p, v in statuses.items()})
        result = subprocess.run(["bash", "-c", driver], capture_output=True, text=True,
                                env=env, timeout=5, check=True)
        return [l for l in result.stdout.splitlines() if l.split(":", 1)[0] in ("OK", "WARN", "FAIL")]

    def test_version_warnings_are_independent_per_port(self):
        for runtime in ("fake_runtime", ""):
            with self.subTest(runtime=runtime, case="later port mismatched"):
                lines = self.run_oracle_loops(runtime, {"54319": "18.6", "54318": "17.4"})
                warns = [l for l in lines if l.startswith("WARN:")]
                self.assertEqual(len(warns), 1, lines)
                self.assertIn("oracle on 54318 reports '17.4'", warns[0])

            with self.subTest(runtime=runtime, case="both ports mismatched"):
                lines = self.run_oracle_loops(runtime, {"54319": "17.4", "54318": "16.2"})
                warns = [l for l in lines if l.startswith("WARN:")]
                self.assertEqual(len(warns), 2, lines)
                self.assertIn("oracle on 54319 reports '17.4'", warns[0])
                self.assertIn("oracle on 54318 reports '16.2'", warns[1])

            with self.subTest(runtime=runtime, case="warning precedes later failure"):
                lines = self.run_oracle_loops(runtime, {"54319": "17.4", "54318": "refused"})
                tags = [l.split(":", 1)[0] for l in lines]
                self.assertEqual(tags, ["OK", "WARN", "FAIL"], lines)
                self.assertIn("54319", lines[0])
                self.assertIn("oracle on 54319 reports '17.4'", lines[1])
                self.assertIn("on 54318", lines[2])

            with self.subTest(runtime=runtime, case="version suffix boundary"):
                lines = self.run_oracle_loops(
                    runtime, {"54319": "18.6 (Debian 18.6-1.pgdg24.04+1)", "54318": "18.61"})
                warns = [l for l in lines if l.startswith("WARN:")]
                self.assertEqual(len(warns), 1, lines)
                self.assertIn("oracle on 54318 reports '18.61'", warns[0])

    def test_other_paths_use_the_shared_config(self):
        self.assertIn('"${PG_SERVER_FLAGS[@]}"', self.text.split("oracle_native()", 1)[1])
        self.assertIn("${ORACLE_FAIL_REASON:-", self.text)
        self.assertNotIn("-c DateStyle", self.text)  # no hand-copied flag lists


if __name__ == "__main__":
    unittest.main()
