"""Zero-dependency Testcontainers-style wrapper for PGArbor's drop-in Postgres container.

Uses the ``ghcr.io/alliecatowo/pgarbor-postgres-dropin`` image (~50ms cold startup)
and requires only the Python standard library plus a local ``docker`` CLI.
"""
from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
import os
import re
import socket
import subprocess
import threading
import time
from typing import Iterator, Mapping, Sequence
from urllib.parse import quote, urlencode

DEFAULT_IMAGE = os.environ.get(
    "PGARBOR_CONTAINER_IMAGE",
    "ghcr.io/alliecatowo/pgarbor-postgres-dropin:latest",
)
DEFAULT_PGDATA = "/var/lib/postgresql/data"

_EPHEMERAL_LOCK = threading.Lock()
_EPHEMERAL_SEQ = 0


def _next_ephemeral_name(prefix: str) -> str:
    global _EPHEMERAL_SEQ
    _validate_branch_name(prefix)
    with _EPHEMERAL_LOCK:
        _EPHEMERAL_SEQ += 1
        seq = _EPHEMERAL_SEQ
    return f"{prefix}-{os.getpid()}-{int(time.time() * 1000)}-{seq}"


def _validate_branch_name(name: str) -> None:
    if not name or name.startswith("-") or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in name):
        raise ValueError(f"invalid branch name: {name!r}")


def _validate_dbname(name: str) -> None:
    if (
        not name
        or name.startswith("-")
        or ".." in name
        or "/" in name
        or "\\" in name
        or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in name)
    ):
        raise ValueError(f"invalid dbname: {name!r}")


def _parse_docker_port(output: str) -> int:
    for line in output.splitlines():
        line = line.strip()
        if not line:
            continue
        match = re.search(r":(\d+)$", line)
        if match:
            return int(match.group(1))
    raise RuntimeError(f"could not parse mapped port from docker port output: {output!r}")


def _format_host_spec(host: str) -> str:
    return f"[{host}]" if ":" in host and not (host.startswith("[") and host.endswith("]")) else host


def _default_probe_tcp(host: str, port: int, timeout: float) -> bool:
    probe_host = host[1:-1] if host.startswith("[") and host.endswith("]") else host
    try:
        with socket.create_connection((probe_host, port), timeout=timeout):
            return True
    except OSError:
        return False


@dataclass(frozen=True)
class EphemeralBranch:
    """Handle yielded by ``PGArborContainer.with_ephemeral_branch``."""

    name: str
    url: str

    def get_connection_url(self) -> str:
        return self.url

    def __str__(self) -> str:
        return self.url


class PGArborContainer:
    """Manage a disposable PGArbor drop-in PostgreSQL container.

    Example::

        with PGArborContainer() as pg:
            url = pg.get_connection_url()
            with pg.with_ephemeral_branch() as branch:
                run_migration(branch.url)
    """

    def __init__(
        self,
        image: str = DEFAULT_IMAGE,
        *,
        port: int = 5432,
        username: str = "postgres",
        password: str | None = None,
        dbname: str = "postgres",
        branch: str = "main",
        auto_branch: bool = True,
        host: str = "127.0.0.1",
        host_port: int | None = None,
        pgdata: str = DEFAULT_PGDATA,
        docker_bin: str = "docker",
        startup_timeout: float = 10.0,
        poll_interval: float = 0.015,
        extra_env: Mapping[str, str] | None = None,
        extra_args: Sequence[str] = (),
        name: str | None = None,
        remove: bool = True,
        runner=subprocess.run,
        probe_tcp=_default_probe_tcp,
    ) -> None:
        _validate_branch_name(branch)
        _validate_dbname(dbname)
        self.image = image
        self.port = port
        self.username = username
        self.password = password
        self.dbname = dbname
        self.branch = branch
        self.auto_branch = auto_branch
        self.host = host
        self.host_port = host_port
        self.pgdata = pgdata
        self.docker_bin = docker_bin
        self.startup_timeout = startup_timeout
        self.poll_interval = poll_interval
        self.extra_env = dict(extra_env or {})
        self.extra_args = list(extra_args)
        self.name = name
        self.remove = remove
        self._runner = runner
        self._probe_tcp = probe_tcp
        self.container_id: str | None = None
        self.mapped_port: int | None = None

    def _db_file_path(self) -> str:
        return f"{self.pgdata.rstrip('/')}/{self.dbname}.pga"

    def _run_docker(
        self,
        args: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        check: bool = True,
    ) -> subprocess.CompletedProcess[str]:
        proc_env = os.environ.copy()
        if env:
            proc_env.update(env)
        return self._runner(
            [self.docker_bin, *args],
            capture_output=True,
            text=True,
            env=proc_env,
            check=check,
        )

    def _build_run_command(self) -> tuple[list[str], dict[str, str]]:
        cmd: list[str] = ["run", "-d"]
        if self.remove:
            cmd.append("--rm")
        if self.name:
            cmd.extend(["--name", self.name])

        host_spec = _format_host_spec(self.host)
        publish = f"{host_spec}:{self.host_port}:{self.port}" if self.host_port else f"{host_spec}::{self.port}"
        cmd.extend(["-p", publish])

        child_env: dict[str, str] = {}
        cmd.extend(["-e", "POSTGRES_USER"])
        child_env["POSTGRES_USER"] = self.username
        cmd.extend(["-e", "POSTGRES_DB"])
        child_env["POSTGRES_DB"] = self.dbname
        cmd.extend(["-e", "PGDATA"])
        child_env["PGDATA"] = self.pgdata
        cmd.extend(["-e", "PGPORT"])
        child_env["PGPORT"] = str(self.port)

        if self.password is not None:
            # Pass only the env key on argv so the password does not appear in process listings.
            cmd.extend(["-e", "POSTGRES_PASSWORD"])
            child_env["POSTGRES_PASSWORD"] = self.password
        else:
            cmd.extend(["-e", "POSTGRES_HOST_AUTH_METHOD"])
            child_env["POSTGRES_HOST_AUTH_METHOD"] = "trust"

        for key, value in self.extra_env.items():
            cmd.extend(["-e", key])
            child_env[key] = value

        cmd.extend(self.extra_args)
        cmd.append(self.image)

        server_args = ["-c", "listen_addresses=*"]
        if self.auto_branch:
            server_args.extend(["--branch-routing", "--auto-branch"])
        cmd.extend(server_args)
        return cmd, child_env

    def start(self) -> "PGArborContainer":
        if self.container_id is not None:
            return self
        cmd, child_env = self._build_run_command()
        res = self._run_docker(cmd, env=child_env)
        cid = res.stdout.strip()
        if not cid:
            raise RuntimeError("docker run did not return a container ID")
        self.container_id = cid
        try:
            if self.host_port is not None:
                self.mapped_port = self.host_port
            else:
                port_res = self._run_docker(["port", cid, f"{self.port}/tcp"])
                self.mapped_port = _parse_docker_port(port_res.stdout)
            self.wait_until_ready()
        except Exception:
            self.stop()
            raise
        return self

    def wait_until_ready(self) -> None:
        if self.container_id is None or self.mapped_port is None:
            raise RuntimeError("container is not started")
        deadline = time.monotonic() + self.startup_timeout
        interval = self.poll_interval
        while True:
            remaining = deadline - time.monotonic()
            if self._probe_tcp(self.host, self.mapped_port, min(0.25, max(0.05, remaining))):
                return
            if remaining <= 0:
                logs_res = self._run_docker(["logs", "--tail", "40", self.container_id], check=False)
                tail = (logs_res.stderr or logs_res.stdout or "").strip()
                msg = f"PGArbor container {self.container_id[:12]} did not become ready on {self.host}:{self.mapped_port} within {self.startup_timeout:.2f}s"
                if tail:
                    msg = f"{msg}\n{tail}"
                raise RuntimeError(msg)
            time.sleep(min(interval, max(0.0, remaining)))
            interval = min(interval * 1.5, 0.1)

    def stop(self) -> None:
        cid = self.container_id
        if cid is None:
            return
        self.container_id = None
        self.mapped_port = None
        self._run_docker(["stop", "-t", "5", cid], check=False)
        if not self.remove:
            self._run_docker(["rm", "-f", cid], check=False)

    def get_exposed_port(self) -> int:
        if self.mapped_port is None:
            raise RuntimeError("container is not started")
        return self.mapped_port

    def get_connection_url(
        self,
        *,
        branch: str | None = None,
        driver: str | None = None,
        query: Mapping[str, str] | None = None,
    ) -> str:
        port = self.get_exposed_port()
        scheme = f"postgresql+{driver}" if driver else "postgresql"
        user = quote(self.username, safe="")
        auth = f"{user}:{quote(self.password, safe='')}" if self.password is not None else user
        target_branch = self.branch if branch is None else branch
        if target_branch and target_branch != "main":
            _validate_branch_name(target_branch)
            db_part = f"{quote(self.dbname, safe='')}%40{quote(target_branch, safe='')}"
        else:
            db_part = quote(self.dbname, safe="")
        host_spec = _format_host_spec(self.host)
        url = f"{scheme}://{auth}@{host_spec}:{port}/{db_part}"
        if query:
            url = f"{url}?{urlencode(query)}"
        return url

    def create_branch(self, name: str, *, from_branch: str | None = None) -> str:
        if self.container_id is None:
            raise RuntimeError("container is not started")
        _validate_branch_name(name)
        parent = self.branch if from_branch is None else from_branch
        _validate_branch_name(parent)
        self._run_docker(
            [
                "exec",
                self.container_id,
                "pgarbor",
                "branch",
                "create",
                name,
                f"--from={parent}",
                "--db",
                self._db_file_path(),
            ]
        )
        return self.get_connection_url(branch=name)

    def delete_branch(self, name: str) -> None:
        if self.container_id is None:
            raise RuntimeError("container is not started")
        _validate_branch_name(name)
        self._run_docker(
            [
                "exec",
                self.container_id,
                "pgarbor",
                "branch",
                "delete",
                name,
                "--yes",
                "--db",
                self._db_file_path(),
            ]
        )

    @contextmanager
    def with_ephemeral_branch(
        self,
        *,
        prefix: str = "ephemeral",
        from_branch: str | None = None,
        driver: str | None = None,
    ) -> Iterator[EphemeralBranch]:
        name = _next_ephemeral_name(prefix)
        self.create_branch(name, from_branch=from_branch)
        primary_exc: BaseException | None = None
        try:
            yield EphemeralBranch(name=name, url=self.get_connection_url(branch=name, driver=driver))
        except BaseException as exc:
            primary_exc = exc
            raise
        finally:
            try:
                self.delete_branch(name)
            except Exception:
                if primary_exc is None:
                    raise

    def __enter__(self) -> "PGArborContainer":
        return self.start()

    def __exit__(self, exc_type, exc, tb) -> None:
        self.stop()
