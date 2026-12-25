"""Frozen harness configuration: pinned oracle identity, GUC profiles, repository paths.

CONTRACT (harness v1). Changing the image digest or a GUC profile is an oracle migration: it goes
through ``contracts/amendments/`` and re-records ``tests/expected/**``.

Source of truth: ``contracts/ARCHITECTURE.md`` section 0 rule 6.
"""

from __future__ import annotations

import os
import shutil
import subprocess
from dataclasses import dataclass, field
from functools import lru_cache
from pathlib import Path

# ---------------------------------------------------------------------------------------------
# Pinned reference (ARCHITECTURE §0.6). CONTRACT
# ---------------------------------------------------------------------------------------------

#: Exact image reference. Never use a tag; the digest *is* the oracle identity.
PG_IMAGE = (
    "docker.io/library/postgres@sha256:"
    "ee424c089b6914364967a22e5a14775073126c4ac9e6b4b2e377d48dfea46f4f"
)
PG_IMAGE_DIGEST = "sha256:ee424c089b6914364967a22e5a14775073126c4ac9e6b4b2e377d48dfea46f4f"
#: ``SHOW server_version`` must return exactly this (checked by oracle.fingerprint).
PG_SERVER_VERSION = "18.7 (Debian 18.7-1.pgdg13+5)"
PG_SERVER_VERSION_NUM = 180007
#: Passed via POSTGRES_INITDB_ARGS when the container data dir is first created.
PG_INITDB_ARGS = "--encoding=UTF8 --locale-provider=builtin --locale=C.UTF-8"
#: Server-level GUCs passed as ``-c name=value`` postgres arguments (container CMD).
#: DateStyle/IntervalStyle/extra_float_digits are PG defaults but are pinned explicitly so a
#: future image default change cannot silently drift the oracle.
PG_SERVER_GUCS: dict[str, str] = {
    "TimeZone": "UTC",
    "DateStyle": "ISO, MDY",
    "IntervalStyle": "postgres",
    "extra_float_digits": "1",
    # Determinism: never let autovacuum/analyze change plans or stats mid-case.
    "autovacuum": "off",
    # Keep error output predictable for comparison.
    "lc_messages": "C.UTF-8",
}
#: Superuser used for all oracle work (trust auth inside the container network).
PG_SUPERUSER = "postgres"
PG_SUPERUSER_PASSWORD = "oracle"

#: Set PGARBOR_ORACLE_CONTAINER and PGARBOR_ORACLE_PORT together to record against a private
#: oracle (same image and settings) when the default one is shared and holds foreign roles.
#: Name of the container the harness owns. The developer container ``pgarbor-oracle`` used by
#: architects for ad-hoc fact checks is NEVER touched by the harness.
HARNESS_CONTAINER_NAME = os.environ.get("PGARBOR_ORACLE_CONTAINER", "pgarbor-harness-pg18")
#: Host port (loopback only) the harness container publishes 5432 on.
HARNESS_CONTAINER_PORT = int(os.environ.get("PGARBOR_ORACLE_PORT", "54319"))
#: Template database every differential case database is cloned from.
CASE_TEMPLATE_DB = "pgarbor_case_template"
#: Prefix of per-case databases (``pgarbor_case_<12 hex>``); anything with this prefix is
#: garbage-collectable by oracle.pool.
CASE_DB_PREFIX = "pgarbor_case_"

# ---------------------------------------------------------------------------------------------
# GUC profiles. CONTRACT
# ---------------------------------------------------------------------------------------------

#: Session GUCs the differential runner sets (as startup ``options``) on BOTH reference and
#: target for every session of every case. Identical to the server pins so that a target that
#: ignores server-level config still runs under the same settings.
DIFFERENTIAL_SESSION_GUCS: dict[str, str] = {
    "TimeZone": "UTC",
    "DateStyle": "ISO, MDY",
    "IntervalStyle": "postgres",
    "extra_float_digits": "1",
    "client_encoding": "UTF8",
    "lc_messages": "C.UTF-8",
}

#: pg_regress profile (src/test/regress/pg_regress.c initialize_environment / create_database).
#: This is a SEPARATE profile from the differential corpus: official expected/*.out files were
#: produced under these settings, so the regress runner must reproduce them exactly.
REGRESS_ENV: dict[str, str] = {
    "PGTZ": "America/Los_Angeles",
    "PGDATESTYLE": "Postgres, MDY",
    "PGOPTIONS": "-c intervalstyle=postgres_verbose",
    "LC_MESSAGES": "C",
    "LANG": "C",
    "PGAPPNAME": "pg_regress",
}
#: psql flags pg_regress_main.c uses for every test file.
REGRESS_PSQL_FLAGS: tuple[str, ...] = (
    "-X", "-a", "-q", "-v", "HIDE_TABLEAM=on", "-v", "HIDE_TOAST_COMPRESSION=on",
)
#: Statements pg_regress.c create_database() issues (with %s = database name) after
#: ``CREATE DATABASE "%s" TEMPLATE=template0``.
REGRESS_DB_SETTINGS: tuple[str, ...] = (
    "ALTER DATABASE \"{db}\" SET lc_messages TO 'C'",
    "ALTER DATABASE \"{db}\" SET lc_monetary TO 'C'",
    "ALTER DATABASE \"{db}\" SET lc_numeric TO 'C'",
    "ALTER DATABASE \"{db}\" SET lc_time TO 'C'",
    "ALTER DATABASE \"{db}\" SET bytea_output TO 'hex'",
    "ALTER DATABASE \"{db}\" SET timezone_abbreviations TO 'Default'",
)

# ---------------------------------------------------------------------------------------------
# Container runtime. Selectable: podman or docker (same flags for everything the harness uses).
# ---------------------------------------------------------------------------------------------

#: Candidate runtimes, in auto-detection order.
CONTAINER_RUNTIMES: tuple[str, ...] = ("docker", "podman")


@lru_cache(maxsize=1)
def container_runtime() -> str:
    """Select one usable CLI: explicit override, then Docker, then Podman.

    An override names a binary or PATH-resolvable executable and is authoritative. Automatic
    selection probes engine availability, not merely executable presence.
    """
    forced = os.environ.get("PGARBOR_CONTAINER_RUNTIME")
    errors = []
    for name in ([forced] if forced is not None else CONTAINER_RUNTIMES):
        path = shutil.which(name) if name.strip() else None
        if not path:
            if forced is not None:
                raise RuntimeError(f"PGARBOR_CONTAINER_RUNTIME {name!r} is not executable or not on PATH")
            continue
        try:
            result = subprocess.run([path, "info"], capture_output=True, text=True, timeout=5)
            if result.returncode == 0:
                return path
            errors.append(f"{name}: {result.stderr.strip()[:200]}")
        except (OSError, subprocess.TimeoutExpired) as exc:
            errors.append(f"{name}: {exc}")
    if errors:
        raise RuntimeError("no engine is usable: " + ", ".join(errors))
    raise RuntimeError("neither docker nor podman is installed")


# ---------------------------------------------------------------------------------------------
# Timeouts (seconds). CONTRACT
# ---------------------------------------------------------------------------------------------

STEP_TIMEOUT_S = 10.0          #: a single step exceeding this on the target => HANG
CASE_TIMEOUT_S = 60.0          #: whole case wall clock budget
BLOCK_SETTLE_S = 0.5           #: grace before declaring an async step "observed blocked"
CONNECT_TIMEOUT_S = 10.0
CONTAINER_READY_TIMEOUT_S = 90.0
REGRESS_TEST_TIMEOUT_S = 300.0  #: per regress .sql file

# ---------------------------------------------------------------------------------------------
# Repository layout. CONTRACT
# ---------------------------------------------------------------------------------------------


def _find_repo_root() -> Path:
    env = os.environ.get("PGARBOR_REPO")
    if env:
        return Path(env).resolve()
    here = Path(__file__).resolve()
    for p in [here, *here.parents]:
        if (p / "contracts" / "ARCHITECTURE.md").is_file():
            return p
    return Path.cwd().resolve()


@dataclass(frozen=True)
class Paths:
    """All repository-relative locations the harness reads or writes."""

    root: Path = field(default_factory=_find_repo_root)

    @property
    def contracts(self) -> Path:
        return self.root / "contracts"

    @property
    def case_schema(self) -> Path:
        return self.root / "contracts" / "oracle" / "case.schema.json"

    @property
    def cases(self) -> Path:
        return self.root / "tests" / "cases"

    @property
    def expected(self) -> Path:
        return self.root / "tests" / "expected"

    @property
    def pg_source(self) -> Path:
        env = os.environ.get("PGARBOR_PG_SOURCE")
        if env:
            return Path(env)
        # Auto-detect the unpacked PG 18.7 source in this checkout or its parent repo (worktrees).
        rel = Path(".claude") / "swarm" / "downloads" / "pg187" / "postgresql-18.7"
        for base in (self.root, *self.root.parents):
            candidate = base / rel
            if (candidate / "src" / "test" / "regress").is_dir():
                return candidate
        return Path.home() / "develop" / "reference" / "postgres-18"

    @property
    def pg_regress_dir(self) -> Path:
        return self.pg_source / "src" / "test" / "regress"

    @property
    def pg_isolation_dir(self) -> Path:
        return self.pg_source / "src" / "test" / "isolation"


#: Reference data, hashed into the oracle manifest. It changes only through a reviewed oracle
#: recording. Glob syntax: fnmatch over repo-relative POSIX paths where ``**`` matches any depth.
PROTECTED_GLOBS: tuple[str, ...] = (
    "contracts/**",
    "harness/oracle/**",
    "tests/expected/**",
)

#: The verifier itself, also hashed into the oracle manifest.
VERIFIER_GLOBS: tuple[str, ...] = (
    "harness/pyproject.toml",
    "harness/pgarbor_harness/**",
    "tests/cases/**",
)

def paths() -> Paths:
    """Return the Paths for the current repository (env ``PGARBOR_REPO`` overrides discovery)."""
    return Paths()
