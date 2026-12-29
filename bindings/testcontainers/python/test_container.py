"""Unit tests for the zero-dependency PGArbor Python container wrapper."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import unittest

from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pgarbor_container import DEFAULT_IMAGE, PGArborContainer, _default_probe_tcp, _parse_docker_port  # noqa: E402


class FakeDocker:
    def __init__(self, port_output: str = "0.0.0.0:54321\n[::]:54321\n") -> None:
        self.calls: list[tuple[list[str], dict[str, str]]] = []
        self.port_output = port_output

    def __call__(self, cmd, *, capture_output=True, text=True, env=None, check=True):
        self.calls.append((list(cmd), dict(env or {})))
        sub = cmd[1] if len(cmd) > 1 else ""
        if sub == "run":
            return subprocess.CompletedProcess(cmd, 0, stdout="abc123def4567890\n", stderr="")
        if sub == "port":
            return subprocess.CompletedProcess(cmd, 0, stdout=self.port_output, stderr="")
        if sub == "logs":
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="boom logs")
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")


class TestPGArborContainer(unittest.TestCase):
    def test_parse_docker_port(self) -> None:
        self.assertEqual(_parse_docker_port("0.0.0.0:55432\n"), 55432)
        self.assertEqual(_parse_docker_port("[::]:49152\n"), 49152)
        with self.assertRaises(RuntimeError):
            _parse_docker_port("no-port-here\n")

    def test_lifecycle_and_secret_not_in_argv(self) -> None:
        docker = FakeDocker()
        pg = PGArborContainer(
            password="s3cr3t/pass@word",
            dbname="app",
            runner=docker,
            probe_tcp=lambda host, port, timeout: True,
        )
        with pg as started:
            self.assertIs(started, pg)
            self.assertEqual(pg.get_exposed_port(), 54321)
            self.assertEqual(
                pg.get_connection_url(),
                "postgresql://postgres:s3cr3t%2Fpass%40word@127.0.0.1:54321/app",
            )
            self.assertEqual(
                pg.get_connection_url(branch="feat/login", driver="psycopg", query={"sslmode": "disable"}),
                "postgresql+psycopg://postgres:s3cr3t%2Fpass%40word@127.0.0.1:54321/app%40feat%2Flogin?sslmode=disable",
            )

        run_cmd, run_env = docker.calls[0]
        self.assertEqual(run_cmd[0], "docker")
        self.assertIn(DEFAULT_IMAGE, run_cmd)
        self.assertIn("--rm", run_cmd)
        self.assertIn("--branch-routing", run_cmd)
        self.assertIn("--auto-branch", run_cmd)
        self.assertNotIn("s3cr3t/pass@word", " ".join(run_cmd))
        self.assertEqual(run_env["POSTGRES_PASSWORD"], "s3cr3t/pass@word")

        stop_cmd, _ = docker.calls[-1]
        self.assertEqual(stop_cmd[:4], ["docker", "stop", "-t", "5"])
        self.assertEqual(stop_cmd[4], "abc123def4567890")

    def test_ephemeral_branch_cleans_up_on_error(self) -> None:
        docker = FakeDocker()
        with PGArborContainer(runner=docker, probe_tcp=lambda *_: True) as pg:
            with self.assertRaisesRegex(ValueError, "boom"):
                with pg.with_ephemeral_branch(prefix="testbr") as br:
                    self.assertTrue(br.name.startswith("testbr-"))
                    self.assertIn(f"%40{br.name}", br.url)
                    self.assertEqual(str(br), br.url)
                    raise ValueError("boom")

        exec_cmds = [cmd for cmd, _ in docker.calls if cmd[1] == "exec"]
        self.assertEqual(len(exec_cmds), 2)
        self.assertEqual(exec_cmds[0][3:6], ["pgarbor", "branch", "create"])
        self.assertEqual(exec_cmds[1][3:6], ["pgarbor", "branch", "delete"])
        self.assertEqual(exec_cmds[0][6], exec_cmds[1][6])
        self.assertIn("--yes", exec_cmds[1])

    def test_invalid_branch_name_rejected(self) -> None:
        docker = FakeDocker()
        with PGArborContainer(runner=docker, probe_tcp=lambda *_: True) as pg:
            with self.assertRaises(ValueError):
                pg.create_branch("-bad")
            with self.assertRaises(ValueError):
                pg.delete_branch("")
            with self.assertRaises(ValueError):
                with pg.with_ephemeral_branch(prefix="-bad"):
                    pass
            with self.assertRaises(ValueError):
                with pg.with_ephemeral_branch(prefix=""):
                    pass

    def test_invalid_dbname_rejected(self) -> None:
        for bad in ("", "-bad", "..", "a/../b", "a/b", r"a\b", "bad\x00name"):
            with self.subTest(dbname=bad):
                with self.assertRaises(ValueError):
                    PGArborContainer(dbname=bad, runner=FakeDocker(), probe_tcp=lambda *_: True)

    def test_readiness_timeout_stops_container(self) -> None:
        docker = FakeDocker()
        pg = PGArborContainer(
            runner=docker,
            probe_tcp=lambda *_: False,
            startup_timeout=0.04,
            poll_interval=0.01,
        )
        with self.assertRaisesRegex(RuntimeError, r"(?s)did not become ready.*boom logs"):
            pg.start()
        self.assertIsNone(pg.container_id)
        self.assertTrue(any(cmd[1] == "stop" for cmd, _ in docker.calls))

    def test_ipv6_host_is_bracketed_in_publish_spec(self) -> None:
        docker = FakeDocker()
        pg = PGArborContainer(host="::1", host_port=15432, runner=docker, probe_tcp=lambda *_: True)
        with pg:
            self.assertEqual(pg.get_connection_url(), "postgresql://postgres@[::1]:15432/postgres")
        run_cmd, _ = docker.calls[0]
        p_idx = run_cmd.index("-p")
        self.assertEqual(run_cmd[p_idx + 1], "[::1]:15432:5432")

        docker2 = FakeDocker()
        pg2 = PGArborContainer(host="::1", runner=docker2, probe_tcp=lambda *_: True)
        with pg2:
            self.assertEqual(pg2.get_connection_url(), "postgresql://postgres@[::1]:54321/postgres")
        run_cmd2, _ = docker2.calls[0]
        p_idx2 = run_cmd2.index("-p")
        self.assertEqual(run_cmd2[p_idx2 + 1], "[::1]::5432")

    def test_pre_bracketed_ipv6_host_and_tcp_probe_unbracket(self) -> None:
        docker = FakeDocker()
        pg = PGArborContainer(host="[::1]", host_port=15432, runner=docker, probe_tcp=lambda *_: True)
        with pg:
            self.assertEqual(pg.get_connection_url(), "postgresql://postgres@[::1]:15432/postgres")
        run_cmd, _ = docker.calls[0]
        p_idx = run_cmd.index("-p")
        self.assertEqual(run_cmd[p_idx + 1], "[::1]:15432:5432")

        fake_conn = mock.MagicMock()
        fake_conn.__enter__.return_value = fake_conn
        fake_conn.__exit__.return_value = False
        with mock.patch("pgarbor_container.socket.create_connection", return_value=fake_conn) as mock_conn:
            self.assertTrue(_default_probe_tcp("[::1]", 15432, 0.25))
            mock_conn.assert_called_once_with(("::1", 15432), timeout=0.25)

    def test_ephemeral_branch_preserves_user_exception_when_delete_fails(self) -> None:
        class FailingDeleteDocker(FakeDocker):
            def __call__(self, cmd, *, capture_output=True, text=True, env=None, check=True):
                if len(cmd) > 5 and cmd[1] == "exec" and cmd[4:6] == ["branch", "delete"]:
                    raise RuntimeError("delete failed")
                return super().__call__(cmd, capture_output=capture_output, text=text, env=env, check=check)

        docker = FailingDeleteDocker()
        with PGArborContainer(runner=docker, probe_tcp=lambda *_: True) as pg:
            with self.assertRaisesRegex(ValueError, "user boom"):
                with pg.with_ephemeral_branch():
                    raise ValueError("user boom")
            with self.assertRaisesRegex(RuntimeError, "delete failed"):
                with pg.with_ephemeral_branch():
                    pass


if __name__ == "__main__":
    unittest.main()
