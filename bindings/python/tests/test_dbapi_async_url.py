"""Offline unit tests for DB-API 2.0, Audit 4 fixes, AsyncConnection, and URL/SQLAlchemy helpers."""
from __future__ import annotations

import asyncio
import json
import sys
import threading
import warnings
from pathlib import Path
from types import SimpleNamespace

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "bindings" / "python"))

import pgarbor  # noqa: E402
from pgarbor.async_conn import AsyncConnection, aconnect  # noqa: E402
from pgarbor.sqlalchemy import (  # noqa: E402
    DIALECT_SPEC,
    create_dbapi_creator,
    parse_pgarbor_url,
    sqlalchemy_url,
)


class _FakeLib:
    """Minimal stub for ctypes CDLL testing without compiling libpgarbor_ffi."""

    def __init__(self, responses):
        self._responses = list(responses)
        self.calls = []
        self.pga_string_free = SimpleNamespace(restype="unset")
        self.pga_cancel = lambda s: (self.calls.append(("cancel", s)), 0)[1]
        self.pga_txn_status = lambda s: ord("T") if self.in_tx else ord("I")
        self.in_tx = False

    def pga_exec_json(self, session, sql_bytes):
        sql = sql_bytes.decode("utf-8")
        self.calls.append(("exec", session, sql))
        if sql == "COMMIT" or sql == "ROLLBACK":
            self.in_tx = False
        elif sql == "BEGIN":
            self.in_tx = True
        return self._responses.pop(0) if self._responses else [{"columns": [], "rows": [], "tag": sql}]

    def pga_exec_params_json(self, session, sql_bytes, nparams, arr):
        params = [arr[i] for i in range(nparams)] if arr else []
        self.calls.append(("exec_params", session, sql_bytes.decode("utf-8"), params))
        return self._responses.pop(0) if self._responses else [{"columns": [], "rows": [], "tag": "INSERT 0 1"}]


def test_dbapi_module_globals_and_exception_hierarchy():
    assert pgarbor.apilevel == "2.0"
    assert pgarbor.threadsafety == 1
    assert pgarbor.paramstyle == "numeric"

    assert issubclass(pgarbor.Warning, Exception)
    assert issubclass(pgarbor.InterfaceError, pgarbor.Error)
    assert issubclass(pgarbor.DatabaseError, pgarbor.Error)
    assert issubclass(pgarbor.DataError, pgarbor.DatabaseError)
    assert issubclass(pgarbor.OperationalError, pgarbor.DatabaseError)
    assert issubclass(pgarbor.IntegrityError, pgarbor.DatabaseError)
    assert issubclass(pgarbor.InternalError, pgarbor.DatabaseError)
    assert issubclass(pgarbor.ProgrammingError, pgarbor.DatabaseError)
    assert issubclass(pgarbor.NotSupportedError, pgarbor.DatabaseError)

    assert isinstance(pgarbor._error_for_sqlstate("23505", "dup"), pgarbor.IntegrityError)
    assert isinstance(pgarbor._error_for_sqlstate("22012", "div0"), pgarbor.DataError)
    assert isinstance(pgarbor._error_for_sqlstate("08003", "closed"), pgarbor.OperationalError)
    assert isinstance(pgarbor._error_for_sqlstate("0A000", "unimpl"), pgarbor.NotSupportedError)
    assert isinstance(pgarbor._error_for_sqlstate("42P01", "missing"), pgarbor.ProgrammingError)
    assert isinstance(pgarbor._error_for_sqlstate("XX000", "boom"), pgarbor.InternalError)
    assert isinstance(pgarbor._error_for_sqlstate("99999", "other"), pgarbor.DatabaseError)


def test_encode_param_hex_encodes_binary_without_nul_truncation():
    assert pgarbor._encode_param(None) is None
    assert pgarbor._encode_param(True) == b"true"
    assert pgarbor._encode_param(False) == b"false"
    assert pgarbor._encode_param(42) == b"42"
    assert pgarbor._encode_param(b"\x00\x01\xffabc") == b"\\x0001ff616263"
    assert pgarbor._encode_param(bytearray(b"\xde\xad\xbe\xef")) == b"\\xdeadbeef"
    assert pgarbor._encode_param(memoryview(b"\x00\x0a")) == b"\\x000a"


def test_branch_url_preserves_existing_options_and_replaces_branch():
    assert (
        pgarbor.branch_url(
            "postgres://u@127.0.0.1:5432/app?sslmode=disable&options=-c%20statement_timeout%3D5000",
            "feat/auth",
            mode="options",
        )
        == "postgres://u@127.0.0.1:5432/app?sslmode=disable&options=-c%20statement_timeout%3D5000%20-c%20pgarbor.branch%3Dfeat%2Fauth"
    )
    assert (
        pgarbor.branch_url(
            "postgres://u@127.0.0.1:5432/app?options=-c%20statement_timeout%3D1000%20-c%20pgarbor.branch%3Dold#frag",
            "new",
            mode="options",
        )
        == "postgres://u@127.0.0.1:5432/app?options=-c%20statement_timeout%3D1000%20-c%20pgarbor.branch%3Dnew#frag"
    )
    assert (
        pgarbor.branch_url(
            "postgres://u@127.0.0.1:5432/app#section",
            "feat",
            mode="options",
        )
        == "postgres://u@127.0.0.1:5432/app?options=-c%20pgarbor.branch%3Dfeat#section"
    )
    for bad in ("feat 1", "feat\t1", "feat\n1", "feat\r1", "feat\x001", "feat\x7f1"):
        with pytest.raises(ValueError):
            pgarbor.branch_url("postgres://u@127.0.0.1:5432/app", bad, mode="options")


def test_ephemeral_name_validation_and_thread_safety():
    for bad in ("", "-bad", "bad\x00", "bad\nname", "bad\x7f"):
        with pytest.raises(ValueError):
            pgarbor._next_ephemeral_name(bad)
    names = []
    lock = threading.Lock()

    def worker():
        local = [pgarbor._next_ephemeral_name("t") for _ in range(50)]
        with lock:
            names.extend(local)

    threads = [threading.Thread(target=worker) for _ in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert len(names) == 200
    assert len(set(names)) == 200


def test_cursor_context_manager_fetchmany_executemany_and_commit_cancel(monkeypatch):
    fake_lib = _FakeLib([
        [{"columns": [{"name": "id", "type_oid": 23}], "rows": [["1"], ["2"], ["3"]], "tag": "SELECT 3"}],
        [{"columns": [], "rows": [], "tag": "INSERT 0 1"}],
        [{"columns": [], "rows": [], "tag": "INSERT 0 2"}],
        [{"columns": [], "rows": [], "tag": "COMMIT"}],
    ])
    monkeypatch.setattr(pgarbor, "_load", lambda: fake_lib)
    monkeypatch.setattr(pgarbor, "_decode_owned_json", lambda doc: doc)

    conn = pgarbor.Connection(1, 2, owns_db=False, branch="main")
    with conn.cursor() as cur:
        cur.execute("SELECT id FROM t")
        cur.arraysize = 2
        assert cur.fetchmany() == [("1",), ("2",)]
        assert cur.fetchmany(5) == [("3",)]
        assert cur.fetchmany() == []
        assert cur.nextset() is None

        cur.executemany("INSERT INTO t VALUES ($1, $2)", [(1, b"\x00\x02"), (2, None)])
        assert cur.rowcount == 3
    assert cur._rows == []

    fake_lib.in_tx = True
    conn.commit()
    assert fake_lib.in_tx is False
    assert ("exec", 2, "COMMIT") in fake_lib.calls

    # Idle rollback is a no-op.
    calls_before = len(fake_lib.calls)
    conn.rollback()
    assert len(fake_lib.calls) == calls_before

    conn.cancel()
    assert ("cancel", 2) in fake_lib.calls

    conn._session = 0
    conn._db = 0


def test_async_connection_dedicated_thread_and_wrap(monkeypatch):
    created_thread = []
    exec_threads = []

    class FakeSyncConn:
        def __init__(self, path, **kwargs):
            created_thread.append(threading.get_ident())
            self.branch = kwargs.get("branch", "main")
            self.closed = False

        def execute(self, sql, params=None):
            exec_threads.append(threading.get_ident())
            cur = SimpleNamespace(
                description=[("v", 23, None, None, None, None, None)],
                rowcount=1,
                statusmessage="SELECT 1",
                _rows=[("1",)],
                fetchone=lambda: ("1",),
                fetchmany=lambda size=None: [("1",)],
                fetchall=lambda: [("1",)],
                close=lambda: None,
                execute=lambda s, p=None: None,
                executemany=lambda s, seq: None,
            )
            return cur

        def cursor(self):
            return self.execute("")

        def commit(self):
            exec_threads.append(threading.get_ident())

        def rollback(self):
            exec_threads.append(threading.get_ident())

        def cancel(self):
            exec_threads.append(threading.get_ident())

        @property
        def transaction_status(self):
            return pgarbor.TRANSACTION_STATUS_IDLE

        def branches(self):
            return [self.branch]

        def close(self):
            exec_threads.append(threading.get_ident())
            self.closed = True

    monkeypatch.setattr(pgarbor, "connect", lambda path, **kw: FakeSyncConn(path, **kw))

    async def run():
        async with await aconnect("dev.pga", branch="feat") as aconn:
            assert aconn.branch == "feat"
            cur = await aconn.execute("SELECT 1")
            assert await cur.fetchall() == [("1",)]
            assert await aconn.branches() == ["feat"]
            assert await aconn.transaction_status() == "idle"
            await aconn.commit()
            await aconn.rollback()
            await aconn.cancel()

        # wrap() uses asyncio.to_thread
        wrapped = AsyncConnection.wrap(FakeSyncConn("mem", branch="main"))
        async with wrapped:
            c = await wrapped.execute("SELECT 1")
            assert await c.fetchone() == ("1",)

    asyncio.run(run())
    assert len(created_thread) == 2
    # All calls on the aconnect() connection stayed on its single creating thread.
    assert set(exec_threads[:6]) == {created_thread[0]}


def test_parse_pgarbor_url_and_sqlalchemy_helper(monkeypatch):
    u = parse_pgarbor_url("pgarbor:///tmp/dev.pga?branch=feat%2F1&readonly=true&create=false")
    assert u.scheme == "pgarbor"
    assert u.path == "/tmp/dev.pga"
    assert u.branch == "feat/1"
    assert u.read_only is True
    assert u.create is False
    assert u.memory is False
    assert u.to_connect_kwargs() == {
        "path": "/tmp/dev.pga",
        "create": False,
        "read_only": True,
        "memory": False,
        "branch": "feat/1",
    }

    mem = parse_pgarbor_url("pgarbor://:memory:?branch=dev")
    assert mem.memory is True
    assert mem.to_connect_kwargs()["path"] == ""
    assert mem.to_connect_kwargs()["memory"] is True
    assert mem.to_connect_kwargs()["branch"] == "dev"

    rel = parse_pgarbor_url("postgresql+pgarbor://./data/app.pga#ignored")
    assert rel.path == "./data/app.pga"
    assert rel.scheme == "postgresql+pgarbor"

    assert sqlalchemy_url("/tmp/app.pga", branch="main") == "postgresql+pgarbor:///tmp/app.pga"
    assert "branch=feat" in sqlalchemy_url("/tmp/app.pga", branch="feat", read_only=True)
    assert DIALECT_SPEC.paramstyle == "numeric"

    captured = {}
    monkeypatch.setattr(pgarbor, "connect", lambda **kw: captured.update(kw) or "CONN")
    creator = create_dbapi_creator("pgarbor:///tmp/x.pga?branch=qa")
    assert creator() == "CONN"
    assert captured["path"] == "/tmp/x.pga"
    assert captured["branch"] == "qa"

    with pytest.raises(ValueError):
        parse_pgarbor_url("mysql://localhost/db")
    with pytest.raises(ValueError):
        parse_pgarbor_url("pgarbor://")
    with pytest.raises(ValueError):
        parse_pgarbor_url("pgarbor://:memory:?readonly=true")
    with pytest.raises(ValueError):
        parse_pgarbor_url("pgarbor:///a.pga?readonly=maybe")


def test_pytest_plugin_dsn_warns_without_server_env(monkeypatch):
    from pgarbor import pytest_plugin

    monkeypatch.delenv("PGARBOR_TEST_DSN", raising=False)
    monkeypatch.delenv("PGARBOR_DSN", raising=False)
    fake_branch = SimpleNamespace(branch="ephemeral-1-1")
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        fn = pytest_plugin.pgarbor_dsn.__wrapped__
        dsn = fn(fake_branch)
    assert "postgres%40ephemeral-1-1" in dsn
    assert any("exclusive in-process" in str(w.message) for w in caught)
    assert json.loads('{"ok":true}')["ok"] is True
