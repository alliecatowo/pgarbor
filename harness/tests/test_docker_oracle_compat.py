"""Unit tests for Docker oracle compatibility, wildcard capability exclusions, and smoke scripts.

Written with ``unittest.TestCase`` (stdlib only) so the module runs identically under both
``python3 -m unittest`` offline and ``pytest`` in CI.
"""

from __future__ import annotations

import importlib.util
import io
import json
import os
import stat
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from typing import Optional

from pgarbor_harness import config
from pgarbor_harness.model import Endpoint
from pgarbor_harness.oracle import container as oc
from pgarbor_harness.oracle.container import (
    ContainerSpec,
    ContainerStatus,
    OracleContainer,
    OracleError,
    regress_mounts,
)
from pgarbor_harness.runner.targets import (
    ALL_KNOWN_CAPABILITIES,
    DsnTarget,
    PgarborTarget,
    PostgresTarget,
    has_capabilities,
)

REPO_ROOT = Path(__file__).resolve().parents[2]
SMOKE_DIR = REPO_ROOT / "harness" / "smoke"


def _load_wire_smoke():
    spec = importlib.util.spec_from_file_location("wire_smoke", SMOKE_DIR / "wire_smoke.py")
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class _FakeRunner:
    def __init__(self) -> None:
        self.calls: list[list[str]] = []
        self._rules: list[tuple[tuple[str, ...], list[tuple[int, str, str]]]] = []

    def on(self, prefix: tuple[str, ...], *results: tuple[int, str, str]) -> "_FakeRunner":
        self._rules.append((tuple(prefix), list(results)))
        return self

    def __call__(self, argv, input_text: Optional[str] = None):
        argv = list(argv)
        self.calls.append(argv)
        best = None
        best_len = -1
        for prefix, results in self._rules:
            if tuple(argv[: len(prefix)]) == prefix and len(prefix) > best_len:
                best, best_len = results, len(prefix)
        if best is None:
            return subprocess.CompletedProcess(argv, 0, "", "")
        rc, out, err = best.pop(0) if len(best) > 1 else best[0]
        return subprocess.CompletedProcess(argv, rc, out, err)


class _FakeClock:
    def __init__(self) -> None:
        self.now = 0.0

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


class DockerOracleContainerTests(unittest.TestCase):
    def setUp(self) -> None:
        self._orig_runtime = config.container_runtime
        self._orig_time = oc.time

    def tearDown(self) -> None:
        oc.time = self._orig_time
        config.container_runtime = self._orig_runtime

    def _set_runtime(self, rt: str) -> None:
        config.container_runtime = lambda: rt

    def _install_fake_clock(self) -> None:
        clock = _FakeClock()
        oc.time = types.SimpleNamespace(monotonic=clock.monotonic, sleep=clock.sleep)  # type: ignore[assignment]

    def test_docker_run_argv_hardened_loopback_and_no_selinux_z(self) -> None:
        self._set_runtime("docker")
        spec = ContainerSpec(mounts=(("/r/regress", "/r/regress", "ro,Z"), ("/r/out", "/r/out", "rw,Z")))
        argv = spec.run_argv()
        self.assertEqual(argv[:5], ["docker", "run", "-d", "--name", config.HARNESS_CONTAINER_NAME])
        sec_idx = argv.index("--security-opt")
        self.assertEqual(argv[sec_idx + 1], "no-new-privileges")
        self.assertNotIn("--privileged", argv)
        port_idx = argv.index("-p")
        self.assertEqual(argv[port_idx + 1], f"127.0.0.1:{config.HARNESS_CONTAINER_PORT}:5432")
        self.assertIn("/r/regress:/r/regress:ro", argv)
        self.assertIn("/r/out:/r/out:rw", argv)
        self.assertFalse(any(tok.endswith(":Z") or tok.endswith(",Z") for tok in argv), argv)
        self.assertIn(config.PG_IMAGE, argv)

    def test_regress_mounts_runtime_specific_selinux_flag(self) -> None:
        self._set_runtime("docker")
        docker_mounts = regress_mounts(Path("/tmp/src"), Path("/tmp/out"))
        self.assertEqual([m[2] for m in docker_mounts], ["ro", "rw"])

        self._set_runtime("podman")
        podman_mounts = regress_mounts(Path("/tmp/src"), Path("/tmp/out"))
        self.assertEqual([m[2] for m in podman_mounts], ["ro,Z", "rw,Z"])

    def test_docker_psql_runs_as_host_uid_gid(self) -> None:
        from pgarbor_harness.regress import psql as regress_psql

        if not hasattr(os, "getuid") or os.getuid() == 0:
            self.skipTest("requires non-root POSIX uid")
        self._set_runtime("docker")
        expected_user = f"{os.getuid()}:{os.getgid()}"
        with tempfile.TemporaryDirectory() as td:
            src = Path(td) / "src"
            out = Path(td) / "out"
            src.mkdir()
            argv = regress_psql.psql_argv("psql", "127.0.0.1", 5432, "regression", src, out)
            self.assertIn("--user", argv)
            self.assertEqual(argv[argv.index("--user") + 1], expected_user)
            self.assertIn("HOME=/tmp", argv)

            seen: list[list[str]] = []
            orig_run = regress_psql.subprocess.run

            def fake_run(cmd, **_kw):
                seen.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, "", "")

            regress_psql.subprocess.run = fake_run  # type: ignore[assignment]
            try:
                pool = regress_psql.PsqlContainerPool(src, out)
                pool.start()
                pool.stop()
            finally:
                regress_psql.subprocess.run = orig_run  # type: ignore[assignment]

            self.assertTrue((out / "results").is_dir())
            run_cmd = seen[0]
            self.assertIn("--user", run_cmd)
            self.assertEqual(run_cmd[run_cmd.index("--user") + 1], expected_user)
            self.assertIn("HOME=/tmp", run_cmd)

        self._set_runtime("podman")
        podman_argv = regress_psql.psql_argv("psql", "127.0.0.1", 5432, "regression", Path("/tmp/src"), Path("/tmp/out"))
        self.assertNotIn("--user", podman_argv)

    def test_docker_ensure_uses_image_inspect_and_pulls_when_absent(self) -> None:
        self._set_runtime("docker")
        self._install_fake_clock()
        fake = (
            _FakeRunner()
            .on(("docker", "container", "inspect"), (1, "", "Error: No such object: pgarbor-harness-pg18"))
            .on(("docker", "image", "inspect"), (1, "", "Error: No such image"))
            .on(("docker", "pull"), (0, "", ""))
            .on(("docker", "run"), (0, "cid\n", ""))
            .on(("docker", "exec", config.HARNESS_CONTAINER_NAME, "pg_isready"), (0, "accepting\n", ""))
            .on(("docker", "exec", config.HARNESS_CONTAINER_NAME, "psql"), (0, "1\n", ""))
        )
        ep = OracleContainer(runner=fake).ensure()
        self.assertEqual(ep.host, "127.0.0.1")
        self.assertEqual(ep.port, config.HARNESS_CONTAINER_PORT)
        self.assertIn(["docker", "image", "inspect", config.PG_IMAGE], fake.calls)
        self.assertFalse(any(c[:3] == ["docker", "image", "exists"] for c in fake.calls))
        pull_idx = fake.calls.index(["docker", "pull", config.PG_IMAGE])
        run_idx = next(i for i, c in enumerate(fake.calls) if c[:2] == ["docker", "run"])
        self.assertLess(pull_idx, run_idx)

    def test_docker_status_resolves_digest_from_image_repo_digests(self) -> None:
        self._set_runtime("docker")
        img_id = "sha256:" + "a" * 64
        container_doc = json.dumps([{
            "Name": "/" + config.HARNESS_CONTAINER_NAME,
            "Image": img_id,
            "State": {"Running": True},
            "HostConfig": {"PortBindings": {"5432/tcp": [{"HostIp": "127.0.0.1", "HostPort": str(config.HARNESS_CONTAINER_PORT)}]}},
            "Mounts": [{"Destination": "/var/lib/postgresql"}],
        }])
        image_doc = json.dumps([{
            "Id": img_id,
            "RepoDigests": [f"postgres@{config.PG_IMAGE_DIGEST}"],
        }])
        fake = (
            _FakeRunner()
            .on(("docker", "container", "inspect"), (0, container_doc, ""))
            .on(("docker", "image", "inspect", img_id), (0, image_doc, ""))
        )
        c = OracleContainer(runner=fake)
        st = c.status()
        self.assertTrue(st.exists and st.running)
        self.assertEqual(st.image_digest, config.PG_IMAGE_DIGEST)
        self.assertEqual(st.host_port, config.HARNESS_CONTAINER_PORT)
        self.assertEqual(c.drift(st), [])

    def test_docker_status_detects_drifted_repo_digest(self) -> None:
        self._set_runtime("docker")
        img_id = "sha256:" + "b" * 64
        wrong_digest = "sha256:" + "f" * 64
        container_doc = json.dumps([{
            "Name": "/" + config.HARNESS_CONTAINER_NAME,
            "Image": img_id,
            "State": {"Running": True},
            "HostConfig": {"PortBindings": {"5432/tcp": [{"HostIp": "127.0.0.1", "HostPort": str(config.HARNESS_CONTAINER_PORT)}]}},
            "Mounts": [],
        }])
        image_doc = json.dumps([{"Id": img_id, "RepoDigests": [f"postgres@{wrong_digest}"]}])
        fake = (
            _FakeRunner()
            .on(("docker", "container", "inspect"), (0, container_doc, ""))
            .on(("docker", "image", "inspect", img_id), (0, image_doc, ""))
        )
        c = OracleContainer(runner=fake)
        st = c.status()
        self.assertEqual(st.image_digest, wrong_digest)
        reasons = c.drift(st)
        self.assertEqual(len(reasons), 1)
        self.assertIn("digest", reasons[0])

    def test_docker_status_missing_no_such_object(self) -> None:
        self._set_runtime("docker")
        fake = _FakeRunner().on(
            ("docker", "container", "inspect"),
            (1, "", "Error response from daemon: No such object: pgarbor-harness-pg18"),
        )
        st = OracleContainer(runner=fake).status()
        self.assertEqual(st, ContainerStatus(exists=False, running=False))

    def test_docker_still_refuses_pgarbor_oracle(self) -> None:
        self._set_runtime("docker")
        fake = _FakeRunner()
        c = OracleContainer(ContainerSpec(name="pgarbor-oracle"), runner=fake)
        with self.assertRaisesRegex(OracleError, "pgarbor-oracle"):
            c.ensure()
        self.assertEqual(fake.calls, [])

    def test_podman_legacy_argv_and_image_exists_preserved(self) -> None:
        self._set_runtime("podman")
        self._install_fake_clock()
        spec = ContainerSpec(mounts=(("/r/regress", "/r/regress", "ro,Z"),))
        argv = spec.run_argv()
        self.assertEqual(
            argv[:7],
            ["podman", "run", "-d", "--name", config.HARNESS_CONTAINER_NAME, "-p",
             f"127.0.0.1:{config.HARNESS_CONTAINER_PORT}:5432"],
        )
        self.assertIn("/r/regress:/r/regress:ro,Z", argv)
        fake = (
            _FakeRunner()
            .on(("podman", "container", "inspect"), (125, "", "Error: no such container"))
            .on(("podman", "image", "exists"), (0, "", ""))
            .on(("podman", "run"), (0, "", ""))
            .on(("podman", "exec", config.HARNESS_CONTAINER_NAME, "pg_isready"), (0, "ok\n", ""))
            .on(("podman", "exec", config.HARNESS_CONTAINER_NAME, "psql"), (0, "1\n", ""))
        )
        OracleContainer(runner=fake).ensure()
        self.assertIn(["podman", "image", "exists", config.PG_IMAGE], fake.calls)


class CapabilityMatchingTests(unittest.TestCase):
    def test_wildcard_with_exclusions_does_not_block_corpus_capabilities(self) -> None:
        extra_caps = ["window-functions", "plpgsql", "cte", "merge", "row-level-security", "partitioning"]
        for cap in extra_caps:
            self.assertNotIn(cap, ALL_KNOWN_CAPABILITIES)

        with tempfile.TemporaryDirectory() as td:
            pg_target = PostgresTarget(pool=object())
            self.assertEqual(has_capabilities(pg_target, extra_caps + ["server-restart"]), [])

            pgarbor_default = PgarborTarget(work_dir=Path(td))
            self.assertEqual(has_capabilities(pgarbor_default, extra_caps + ["server-restart"]), [])

            pgarbor_no_restart = PgarborTarget(
                work_dir=Path(td),
                missing_capabilities=frozenset({"server-restart", "copy"}),
            )
            self.assertEqual(has_capabilities(pgarbor_no_restart, extra_caps), [])
            self.assertEqual(
                has_capabilities(pgarbor_no_restart, ["window-functions", "server-restart", "copy"]),
                ["server-restart", "copy"],
            )

            pgarbor_none = PgarborTarget(work_dir=Path(td), missing_capabilities=frozenset({"*"}))
            self.assertEqual(has_capabilities(pgarbor_none, ["select"]), ["select"])

    def test_dsn_target_wildcard_blocks_only_server_restart(self) -> None:
        dsn = DsnTarget(Endpoint("127.0.0.1", 5432, "postgres"))
        self.assertEqual(has_capabilities(dsn, ["window-functions", "plpgsql", "select"]), [])
        self.assertEqual(has_capabilities(dsn, ["server-restart"]), ["server-restart"])

        dsn_with_restart = DsnTarget(
            Endpoint("127.0.0.1", 5432, "postgres"),
            capabilities=frozenset({"*", "server-restart"}),
        )
        self.assertEqual(has_capabilities(dsn_with_restart, ["server-restart", "plpgsql"]), [])

        dsn_allowlist = DsnTarget(
            Endpoint("127.0.0.1", 5432, "postgres"),
            capabilities=frozenset({"select", "insert"}),
        )
        self.assertEqual(has_capabilities(dsn_allowlist, ["select", "plpgsql"]), ["plpgsql"])


class WireAndPsqlSmokeTests(unittest.TestCase):
    def test_wire_smoke_listening_parser_and_expected_errors(self) -> None:
        ws = _load_wire_smoke()
        self.assertEqual(ws.parse_listening_port("pgarbor: listening on 127.0.0.1:41873\n"), 41873)
        self.assertIsNone(ws.parse_listening_port("pgarbor: listening on 0.0.0.0:41873\n"))
        self.assertIsNone(ws.parse_listening_port("pgarbor: url: postgres://postgres@127.0.0.1:41873/postgres\n"))
        self.assertNotIn("INSERT INTO t(a) VALUES (1)", ws.QUERIES)
        self.assertIn(("INSERT INTO t(a) VALUES (1)", "23505"), ws.EXPECTED_ERRORS)

        logs: list[str] = []
        stream = io.StringIO("pgarbor: starting\npgarbor: listening on 127.0.0.1:54399\n")
        port, thread = ws.wait_for_listening_port(stream, logs, timeout_s=2.0)
        thread.join(timeout=2.0)
        self.assertEqual(port, 54399)
        self.assertEqual(len(logs), 2)

        eof_logs: list[str] = []
        eof_port, eof_thread = ws.wait_for_listening_port(io.StringIO("fatal: failed\n"), eof_logs, timeout_s=2.0)
        eof_thread.join(timeout=2.0)
        self.assertIsNone(eof_port)

    def test_wire_smoke_exits_nonzero_when_server_fails_before_listening(self) -> None:
        ws = _load_wire_smoke()
        with tempfile.TemporaryDirectory() as td:
            fake_bin = Path(td) / "fake-pgarbor"
            fake_bin.write_text(
                f"#!{sys.executable}\n"
                "import sys\n"
                "if sys.argv[1] == 'init':\n"
                "    open(sys.argv[2], 'wb').close()\n"
                "    sys.exit(0)\n"
                "sys.stderr.write('simulated bind failure\\n')\n"
                "sys.exit(2)\n",
                encoding="utf-8",
            )
            fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IXUSR)

            had_psycopg = "psycopg" in sys.modules
            orig_psycopg = sys.modules.get("psycopg")
            if not had_psycopg:
                stub = types.ModuleType("psycopg")
                stub.Error = RuntimeError  # type: ignore[attr-defined]
                sys.modules["psycopg"] = stub
            try:
                rc = ws.run_smoke(str(fake_bin), requested_port=0, ready_timeout_s=2.0)
                self.assertEqual(rc, 1)
            finally:
                if not had_psycopg:
                    sys.modules.pop("psycopg", None)
                elif orig_psycopg is not None:
                    sys.modules["psycopg"] = orig_psycopg

    def test_psql_smoke_fails_closed_when_psql_missing(self) -> None:
        script = SMOKE_DIR / "psql_smoke.sh"
        self.assertTrue(os.access(script, os.X_OK), "psql_smoke.sh must be executable")
        with tempfile.TemporaryDirectory() as td:
            dummy = Path(td) / "pgarbor"
            dummy.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            dummy.chmod(0o755)
            env = dict(os.environ)
            env["PGARBOR_BIN"] = str(dummy)
            env["PSQL_BIN"] = "pgarbor-nonexistent-psql-binary"
            proc = subprocess.run([str(script)], env=env, capture_output=True, text=True, check=False)
            self.assertEqual(proc.returncode, 2)
            self.assertIn(config.PG_IMAGE, proc.stderr)


if __name__ == "__main__":
    unittest.main()
