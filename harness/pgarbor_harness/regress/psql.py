"""ORACLE-05: run ``psql`` exactly like pg_regress does, using psql FROM THE PINNED ORACLE IMAGE.

Lease HAR-16.

No local psql is required or used: psql 18.7 from ``config.PG_IMAGE`` runs in a throwaway
container on the host network so it can reach any loopback target (PG oracle on 54319 or a
PGArbor server on an ephemeral port).

pg_regress semantics reproduced (src/test/regress/pg_regress.c initialize_environment,
pg_regress_main.c psql_start_test; reference reading):
  * command: ``psql -X -a -q -d <db> -v HIDE_TABLEAM=on -v HIDE_TOAST_COMPRESSION=on``
    (config.REGRESS_PSQL_FLAGS) with the test's .sql on STDIN and stdout+stderr BOTH
    redirected to the SAME results file (``> out 2>&1``). The merge must happen INSIDE the
    container (podman/docker forward stdout/stderr as separate streams, which would reorder error
    lines relative to echoed queries), hence ``sh -c 'exec psql "$@" > "$OUT" 2>&1' sh ...``.
  * environment (config.REGRESS_ENV plus): ``PGAPPNAME=pg_regress/<testname>``,
    ``PG_ABS_SRCDIR=<regress_dir>``, ``PG_ABS_BUILDDIR=<out_dir>``, ``PG_LIBDIR=<regress_dir>``
    (no regress.so exists there; tests needing it fail identically on every target),
    ``PG_DLSUFFIX=.so``, ``PGHOST``, ``PGPORT``, ``PGUSER=postgres``;
    LC_ALL/LANGUAGE unset.
  * mounts: identical-path mounts of regress_dir (ro) and out_dir (rw) — see
    oracle.container.regress_mounts — so ``\\getenv abs_srcdir`` paths are valid for psql's
    client-side ``\\copy`` AND for server-side ``COPY`` on both the oracle container (which has
    the same mounts) and a host-run PGArbor.

podman argv (exact order; unit-tested with a fake runner). ``podman`` is config.container_runtime()
and may be ``docker``; the flags are identical, so the example below shows podman::

    podman run --rm -i --network host
      -e K=V ... (sorted by K)
      -v <regress_dir>:<regress_dir>:ro,Z -v <out_dir>:<out_dir>:rw,Z
      -w <out_dir> --entrypoint sh <PG_IMAGE>
      -c 'exec psql "$@" > "$PGARBOR_OUT" 2>&1' sh
      -X -a -q -d <db> -v HIDE_TABLEAM=on -v HIDE_TOAST_COMPRESSION=on

with ``-e PGARBOR_OUT=<out_dir>/results/<test>.out``. Exit codes: psql returns 0 (normal; SQL
errors do not change it without ON_ERROR_STOP), 1 fatal psql error, 2 connection lost /
couldn't connect, 3 script error. The runner records the code; 2 is a CRASH candidate.
Timeout: config.REGRESS_TEST_TIMEOUT_S -> ``<runtime> kill`` the named container
(``--name pgarbor-psql-<test>-<pid>``; add ``--name`` right after ``-i``) and return
timed_out=True.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import threading
import time
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Optional, Sequence

from .. import config
from ..oracle.container import OracleError, is_docker, regress_mounts, runtime

#: Result file names derive from the test name; container names must match this charset.
_UNSAFE_NAME_CHARS = re.compile(r"[^A-Za-z0-9_.-]")
#: Matches PostgreSQL 18.7 exactly (and not e.g. 18.70).
_NATIVE_PSQL_187_RE = re.compile(r"^psql \(PostgreSQL\) 18\.7(?:\s|$)")
_MISS: object = object()
_NATIVE_PSQL_LOCK = threading.Lock()
_NATIVE_PSQL_CACHE: dict[tuple[Optional[str], Optional[str], object, object], Optional[str]] = {}


def clear_native_psql_cache() -> None:
    """Clear cached ``native_psql_path()`` probe results."""
    with _NATIVE_PSQL_LOCK:
        _NATIVE_PSQL_CACHE.clear()


def _is_psql_187(binary: str) -> bool:
    try:
        ver = subprocess.run([binary, "--version"], capture_output=True, text=True,
                             timeout=5, check=False)
    except (OSError, subprocess.SubprocessError):
        return False
    return ver.returncode == 0 and _NATIVE_PSQL_187_RE.match(ver.stdout.strip()) is not None


def native_psql_path() -> Optional[str]:
    """Return a verified local ``psql 18.7`` binary when ``PGARBOR_NATIVE_PSQL=1`` is set.

    Checks ``PATH`` first, then ``mise which psql``. Returns ``None`` unless the env opt-in is
    enabled and ``<binary> --version`` starts with ``psql (PostgreSQL) 18.7``.
    """
    env_flag = os.environ.get("PGARBOR_NATIVE_PSQL")
    if env_flag != "1":
        return None
    key = (env_flag, os.environ.get("PATH"), shutil.which, subprocess.run)
    with _NATIVE_PSQL_LOCK:
        cached = _NATIVE_PSQL_CACHE.get(key, _MISS)
    if cached is not _MISS:
        return cached  # type: ignore[return-value]
    result: Optional[str] = None
    found = shutil.which("psql")
    if found and _is_psql_187(found):
        result = found
    else:
        try:
            mise = subprocess.run(["mise", "which", "psql"], capture_output=True, text=True,
                                  timeout=5, check=False)
            if mise.returncode == 0:
                path = mise.stdout.strip()
                if path and path != found and _is_psql_187(path):
                    result = path
        except (OSError, subprocess.SubprocessError):
            pass
    with _NATIVE_PSQL_LOCK:
        _NATIVE_PSQL_CACHE[key] = result
    return result


def _native_env(extra: dict[str, str]) -> dict[str, str]:
    env = os.environ.copy()
    env.pop("LC_ALL", None)
    env.pop("LANGUAGE", None)
    env.update(extra)
    return env


def _run_native_psql(binary: str, test: str, sql_file: Path, host: str, port: int, db: str,
                     regress_dir: Path, out_dir: Path, timeout_s: float) -> PsqlRun:
    results_dir = out_dir.resolve() / "results"
    results_dir.mkdir(parents=True, exist_ok=True)
    out_file = results_dir / f"{test}.out"
    out_file.unlink(missing_ok=True)
    env = _native_env(psql_env_vars(test, host, port, regress_dir, out_dir))
    argv = [binary, *config.REGRESS_PSQL_FLAGS[:3], "-d", db, *config.REGRESS_PSQL_FLAGS[3:]]
    stdin = sql_file.read_bytes()
    start = time.monotonic()
    code: Optional[int]
    err = ""
    timed_out = False
    try:
        with out_file.open("wb") as out_fh:
            proc = subprocess.run(argv, input=stdin, stdout=out_fh, stderr=subprocess.STDOUT,
                                  env=env, cwd=str(out_dir.resolve()), timeout=timeout_s,
                                  check=False)
        code = proc.returncode
    except subprocess.TimeoutExpired:
        code, timed_out = None, True
        err = f"timed out after {timeout_s:g}s; kill issued"
    except OSError as e:
        raise OracleError(f"cannot run native psql {binary!r}: {e}") from e
    elapsed_ms = int((time.monotonic() - start) * 1000)
    return PsqlRun(test=test, out_file=out_file, exit_code=code, timed_out=timed_out,
                   elapsed_ms=elapsed_ms, stderr=err)


def _run_native_admin_sql(binary: str, sql: str, host: str, port: int, db: str) -> tuple[int, str]:
    env = _native_env({
        "PGHOST": host,
        "PGPORT": str(port),
        "PGUSER": config.PG_SUPERUSER,
    })
    argv = [binary, "-X", "-q", "-v", "ON_ERROR_STOP=1", "-d", db, "-c", sql]
    try:
        proc = subprocess.run(argv, input=b"", stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              env=env, timeout=config.REGRESS_TEST_TIMEOUT_S, check=False)
    except subprocess.TimeoutExpired:
        return 124, f"admin sql timed out after {config.REGRESS_TEST_TIMEOUT_S:g}s"
    except OSError as e:
        raise OracleError(f"cannot run native psql {binary!r}: {e}") from e
    return proc.returncode, proc.stdout.decode("utf-8", errors="replace")


@dataclass
class PsqlRun:
    test: str
    out_file: Path
    exit_code: Optional[int]
    timed_out: bool
    elapsed_ms: int
    stderr: str = ""     #: container runtime's own stderr (not psql's; psql's goes to out_file)


def psql_env_vars(test: str, host: str, port: int, regress_dir: Path, out_dir: Path) -> dict[str, str]:
    """Sorted environment variables for one pg_regress psql invocation."""
    src = str(regress_dir.resolve())
    out = str(out_dir.resolve())
    result_file = f"{out}/results/{test}.out"
    env = dict(config.REGRESS_ENV)
    env.update({
        "PGAPPNAME": f"pg_regress/{test}",
        "PGARBOR_OUT": result_file,
        "PG_ABS_SRCDIR": src,
        "PG_ABS_BUILDDIR": out,
        "PG_LIBDIR": src,
        "PG_DLSUFFIX": ".so",
        "PGHOST": host,
        "PGPORT": str(port),
        "PGUSER": config.PG_SUPERUSER,
    })
    return env


def _docker_user_args() -> list[str]:
    """Run Docker psql containers as the host uid:gid so host-run PGArbor can overwrite
    files created by psql (e.g. psql.sql's \\g + COPY TO :g_out_file) on Linux."""
    if not is_docker() or not hasattr(os, "getuid"):
        return []
    uid = os.getuid()
    if uid == 0:
        return []
    return ["--user", f"{uid}:{os.getgid()}", "-e", "HOME=/tmp"]


def psql_argv(test: str, host: str, port: int, db: str, regress_dir: Path, out_dir: Path,
              image: str = config.PG_IMAGE) -> list[str]:
    """Build the exact podman/docker argv from the module docstring."""
    out = str(out_dir.resolve())
    safe = _UNSAFE_NAME_CHARS.sub("_", test)
    name = f"pgarbor-psql-{safe}-{os.getpid()}"
    env = psql_env_vars(test, host, port, regress_dir, out_dir)
    argv: list[str] = [runtime(), "run", "--rm", "-i", "--name", name, "--network", "host"]
    argv += _docker_user_args()
    for key in sorted(env):
        argv += ["-e", f"{key}={env[key]}"]
    for host_path, cont_path, opts in regress_mounts(regress_dir, out_dir):
        argv += ["-v", f"{host_path}:{cont_path}:{opts}"]
    argv += ["-w", out, "--entrypoint", "sh", image,
             "-c", 'exec psql "$@" > "$PGARBOR_OUT" 2>&1', "sh"]
    argv += list(config.REGRESS_PSQL_FLAGS[:3])  # -X -a -q
    argv += ["-d", db]
    argv += list(config.REGRESS_PSQL_FLAGS[3:])  # -v HIDE_TABLEAM=on -v HIDE_TOAST_COMPRESSION=on
    return argv


class PsqlContainerPool:
    """Persistent container running the pinned PG_IMAGE for fast ``<runtime> exec`` psql runs.

    Activated opt-in via ``PGARBOR_FAST_PSQL=1``. Uses the exact same mounts, working directory,
    environment variables, psql flags, and stdin/stdout+stderr redirection as ``run_psql``.
    """

    def __init__(self, regress_dir: Path, out_dir: Path, image: str = config.PG_IMAGE) -> None:
        self.regress_dir = regress_dir.resolve()
        self.out_dir = out_dir.resolve()
        self.image = image
        self.name = f"pgarbor-psql-pool-{os.getpid()}-{uuid.uuid4().hex[:8]}"
        self._started = False

    def __enter__(self) -> "PsqlContainerPool":
        self.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self.stop()

    def start(self) -> None:
        self.out_dir.mkdir(parents=True, exist_ok=True)
        (self.out_dir / "results").mkdir(parents=True, exist_ok=True)
        argv: list[str] = [runtime(), "run", "-d", "--rm", "--name", self.name, "--network", "host"]
        argv += _docker_user_args()
        for host_path, cont_path, opts in regress_mounts(self.regress_dir, self.out_dir):
            argv += ["-v", f"{host_path}:{cont_path}:{opts}"]
        argv += ["-w", str(self.out_dir), "--entrypoint", "sh", self.image,
                 "-c", "trap 'exit 0' TERM INT; while :; do sleep 60 & wait $!; done"]
        proc = subprocess.run(argv, capture_output=True, text=True, timeout=60, check=False)
        if proc.returncode != 0:
            raise OracleError(f"failed to start PsqlContainerPool {self.name}: {proc.stderr.strip()}")
        self._started = True

    def stop(self) -> None:
        if not self._started:
            return
        self._started = False
        subprocess.run([runtime(), "rm", "-f", self.name], capture_output=True, timeout=30, check=False)

    def _exec_argv(self, env: dict[str, str], cmd_script: str, psql_args: Sequence[str]) -> list[str]:
        argv: list[str] = [runtime(), "exec", "-i", "-w", str(self.out_dir)]
        for key in sorted(env):
            argv += ["-e", f"{key}={env[key]}"]
        argv += [self.name, "sh", "-c", cmd_script, "sh", *psql_args]
        return argv

    def run_psql(self, test: str, sql_file: Path, host: str, port: int, db: str,
                 regress_dir: Path, out_dir: Path,
                 timeout_s: float = config.REGRESS_TEST_TIMEOUT_S) -> PsqlRun:
        results_dir = out_dir.resolve() / "results"
        results_dir.mkdir(parents=True, exist_ok=True)
        out_file = results_dir / f"{test}.out"
        out_file.unlink(missing_ok=True)
        env = psql_env_vars(test, host, port, regress_dir, out_dir)
        pid_file = f"{out_dir.resolve()}/results/.{test}.{uuid.uuid4().hex[:8]}.pid"
        env["PGARBOR_PID_FILE"] = pid_file
        psql_args = [*config.REGRESS_PSQL_FLAGS[:3], "-d", db, *config.REGRESS_PSQL_FLAGS[3:]]
        script = 'echo $$ > "$PGARBOR_PID_FILE"; exec psql "$@" > "$PGARBOR_OUT" 2>&1'
        argv = self._exec_argv(env, script, psql_args)
        stdin = sql_file.read_bytes()
        start = time.monotonic()
        code: Optional[int]
        err = ""
        timed_out = False
        try:
            proc = subprocess.run(argv, input=stdin, capture_output=True, timeout=timeout_s, check=False)
            code = proc.returncode
            err = proc.stderr.decode("utf-8", errors="replace")
        except subprocess.TimeoutExpired:
            code, timed_out = None, True
            err = f"timed out after {timeout_s:g}s; kill issued"
            try:
                pid_txt = Path(pid_file).read_text(encoding="utf-8").strip()
                if pid_txt.isdigit():
                    subprocess.run([runtime(), "exec", self.name, "kill", "-TERM", pid_txt],
                                   capture_output=True, timeout=10, check=False)
                    subprocess.run([runtime(), "exec", self.name, "kill", "-KILL", pid_txt],
                                   capture_output=True, timeout=10, check=False)
            except (OSError, subprocess.SubprocessError):
                pass
        finally:
            try:
                Path(pid_file).unlink(missing_ok=True)
            except OSError:
                pass
        elapsed_ms = int((time.monotonic() - start) * 1000)
        return PsqlRun(test=test, out_file=out_file, exit_code=code, timed_out=timed_out,
                       elapsed_ms=elapsed_ms, stderr=err)

    def run_admin_sql(self, sql: str, host: str, port: int, db: str = "postgres") -> tuple[int, str]:
        env = {
            "PGHOST": host,
            "PGPORT": str(port),
            "PGUSER": config.PG_SUPERUSER,
        }
        argv = self._exec_argv(
            env,
            'exec psql "$@" 2>&1',
            ["-X", "-q", "-v", "ON_ERROR_STOP=1", "-d", db, "-c", sql],
        )
        try:
            proc = subprocess.run(argv, input=b"", capture_output=True,
                                  timeout=config.REGRESS_TEST_TIMEOUT_S, check=False)
        except subprocess.TimeoutExpired:
            return 124, f"admin sql timed out after {config.REGRESS_TEST_TIMEOUT_S:g}s"
        out = proc.stdout.decode("utf-8", errors="replace")
        err = proc.stderr.decode("utf-8", errors="replace")
        if err.strip():
            out += err
        return proc.returncode, out


_ACTIVE_POOL: threading.local = threading.local()


def set_active_pool(pool: Optional[PsqlContainerPool]) -> None:
    _ACTIVE_POOL.pool = pool


def get_active_pool() -> Optional[PsqlContainerPool]:
    return getattr(_ACTIVE_POOL, "pool", None)


_SHARED_POOL: Optional[PsqlContainerPool] = None
_SHARED_POOL_LOCK = threading.Lock()


def set_shared_pool(pool: Optional[PsqlContainerPool]) -> None:
    global _SHARED_POOL
    with _SHARED_POOL_LOCK:
        _SHARED_POOL = pool


def _get_pool() -> Optional[PsqlContainerPool]:
    local = get_active_pool()
    if local is not None:
        return local
    with _SHARED_POOL_LOCK:
        return _SHARED_POOL


def _container_run(argv: Sequence[str], stdin: bytes, timeout: float) -> "subprocess.CompletedProcess[bytes]":
    """Run the container runtime with captured output. On timeout, ``<runtime> kill`` the named
    container and re-raise ``subprocess.TimeoutExpired``. A missing runtime binary is a harness error."""
    try:
        return subprocess.run(list(argv), input=stdin, capture_output=True,
                              timeout=timeout, check=False)
    except subprocess.TimeoutExpired:
        name = argv[argv.index("--name") + 1]
        subprocess.run([runtime(), "kill", name], capture_output=True, check=False)
        raise
    except OSError as e:
        raise OracleError(f"cannot run {argv[0]!r} (is podman or docker installed?): {e}") from e


def _default_runner(argv: Sequence[str], stdin: bytes, timeout: float) -> tuple[int, str]:
    proc = _container_run(argv, stdin, timeout)
    return proc.returncode, proc.stderr.decode("utf-8", errors="replace")


def run_psql(test: str, sql_file: Path, host: str, port: int, db: str, regress_dir: Path,
             out_dir: Path, timeout_s: float = config.REGRESS_TEST_TIMEOUT_S,
             runner: Optional[Callable[[Sequence[str], bytes, float], tuple[int, str]]] = None
             ) -> PsqlRun:
    """Run one test file. ``runner(argv, stdin_bytes, timeout) -> (exit_code, stderr)`` is
    injectable for tests; default uses subprocess.run(input=..., timeout=...). Creates
    ``out_dir/results`` first."""
    if runner is None:
        native = native_psql_path()
        if native is not None:
            return _run_native_psql(native, test, sql_file, host, port, db, regress_dir, out_dir,
                                    timeout_s)
        pool = _get_pool()
        if pool is not None:
            return pool.run_psql(test, sql_file, host, port, db, regress_dir, out_dir, timeout_s)
    results_dir = out_dir.resolve() / "results"
    results_dir.mkdir(parents=True, exist_ok=True)
    out_file = results_dir / f"{test}.out"
    out_file.unlink(missing_ok=True)  # A previous launch must never supply this run's evidence.
    argv = psql_argv(test, host, port, db, regress_dir, out_dir)
    stdin = sql_file.read_bytes()
    run = runner if runner is not None else _default_runner
    start = time.monotonic()
    code: Optional[int]
    err = ""
    timed_out = False
    try:
        code, err = run(argv, stdin, timeout_s)
    except subprocess.TimeoutExpired:
        code, timed_out = None, True
        err = f"timed out after {timeout_s:g}s; kill issued"
    elapsed_ms = int((time.monotonic() - start) * 1000)
    return PsqlRun(test=test, out_file=out_file, exit_code=code, timed_out=timed_out,
                   elapsed_ms=elapsed_ms, stderr=err)


def run_admin_sql(sql: str, host: str, port: int, db: str = "postgres") -> tuple[int, str]:
    """Run admin SQL (e.g. CREATE DATABASE "regression") through the same image's psql with
    ``-X -q -v ON_ERROR_STOP=1 -c <sql>``; return (exit_code, combined output)."""
    native = native_psql_path()
    if native is not None:
        return _run_native_admin_sql(native, sql, host, port, db)
    pool = _get_pool()
    if pool is not None:
        return pool.run_admin_sql(sql, host, port, db)
    name = f"pgarbor-psql-admin-{uuid.uuid4().hex[:12]}"
    argv = [runtime(), "run", "--rm", "-i", "--name", name, "--network", "host",
            "-e", f"PGHOST={host}", "-e", f"PGPORT={port}",
            "-e", f"PGUSER={config.PG_SUPERUSER}",
            "--entrypoint", "sh", config.PG_IMAGE,
            "-c", 'exec psql "$@" 2>&1', "sh",
            "-X", "-q", "-v", "ON_ERROR_STOP=1", "-d", db, "-c", sql]
    try:
        proc = _container_run(argv, b"", config.REGRESS_TEST_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        # 124 follows coreutils ``timeout``: the statement never completed.
        return 124, f"admin sql timed out after {config.REGRESS_TEST_TIMEOUT_S:g}s"
    out = proc.stdout.decode("utf-8", errors="replace")
    err = proc.stderr.decode("utf-8", errors="replace")
    if err.strip():
        out += err
    return proc.returncode, out
