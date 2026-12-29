"""pytest plugin providing ephemeral copy-on-write PGArbor branch fixtures.

Registered automatically via the ``pytest11`` entry point when installed, or load explicitly with
``pytest_plugins = ["pgarbor.pytest_plugin"]``.
"""
from __future__ import annotations

import os
import warnings
from pathlib import Path
from typing import Iterator

import pytest

import pgarbor

DEFAULT_DSN = "postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable"


def make_ephemeral_branch_fixture(
    db_fixture: str = "pgarbor_db",
    *,
    from_branch: str = "main",
    scope: str = "function",
):
    """Build a pytest fixture yielding an isolated ephemeral branch from ``db_fixture``.

    The target fixture may return either an open :class:`pgarbor.Connection` or a filesystem path
    to a ``.pga`` file.
    """

    @pytest.fixture(scope=scope)
    def _branch_fixture(request: pytest.FixtureRequest) -> Iterator[pgarbor.EphemeralBranch]:
        source = request.getfixturevalue(db_fixture)
        if isinstance(source, pgarbor.Connection):
            with source.ephemeral_branch(from_branch=from_branch) as br:
                yield br
        else:
            path = os.fspath(source)
            with pgarbor.connect(path, create=not Path(path).exists()) as conn:
                with conn.ephemeral_branch(from_branch=from_branch) as br:
                    yield br

    return _branch_fixture


@pytest.fixture(scope="session")
def pgarbor_db(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pgarbor.Connection]:
    """Session-scoped PGArbor database connection.

    Uses ``PGARBOR_TEST_DB`` when set; otherwise creates a fresh temporary ``.pga`` file.
    """
    env_path = os.environ.get("PGARBOR_TEST_DB")
    if env_path:
        create = not Path(env_path).exists()
        path = env_path
    else:
        path = str(tmp_path_factory.mktemp("pgarbor") / "pytest.pga")
        create = True
    with pgarbor.connect(path, create=create) as conn:
        yield conn


pgarbor_branch = make_ephemeral_branch_fixture("pgarbor_db", from_branch="main", scope="function")


@pytest.fixture(scope="function")
def pgarbor_dsn(pgarbor_branch: pgarbor.EphemeralBranch) -> str:
    """Routed PostgreSQL DSN targeting the current test's ``pgarbor_branch``.

    Note: ``pgarbor_branch`` holds an exclusive in-process FFI lock on the local ``.pga`` file.
    Set ``PGARBOR_TEST_DSN`` (or ``PGARBOR_DSN``) to a running ``pgarbor serve`` endpoint when
    connecting over the wire protocol; otherwise ``DEFAULT_DSN`` cannot open the same locked file.
    """
    base_dsn = os.environ.get("PGARBOR_TEST_DSN") or os.environ.get("PGARBOR_DSN")
    if not base_dsn:
        warnings.warn(
            "PGARBOR_TEST_DSN/PGARBOR_DSN is not set; pgarbor_branch holds an exclusive in-process "
            "FFI lock on the local .pga file, so DEFAULT_DSN (127.0.0.1:5432) cannot open the same file. "
            "Use pgarbor_branch directly or point PGARBOR_TEST_DSN at a running `pgarbor serve` instance.",
            UserWarning,
            stacklevel=2,
        )
        base_dsn = DEFAULT_DSN
    return pgarbor.branch_url(base_dsn, pgarbor_branch.branch)
