import os
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "bindings" / "python"))


@pytest.fixture(scope="session", autouse=True)
def build_lib():
    subprocess.run(["cargo", "build", "-p", "pgarbor-ffi"], cwd=ROOT, check=True)
    os.environ.setdefault("PGARBOR_LIB", str(ROOT / "target" / "debug" / "libpgarbor_ffi.so"))
    if sys.platform == "darwin":
        os.environ["PGARBOR_LIB"] = str(ROOT / "target" / "debug" / "libpgarbor_ffi.dylib")


def test_create_insert_select_error_reopen(tmp_path):
    import pgarbor

    path = str(tmp_path / "py.pga")
    conn = pgarbor.connect(path)
    assert conn.execute("SELECT 1 AS one").fetchall() == [("1",)]
    conn.execute("CREATE TABLE t(id int primary key, n text)")
    cur = conn.execute("INSERT INTO t VALUES (1,'a'),(2,NULL)")
    assert cur.rowcount == 2
    cur = conn.execute("SELECT id, n FROM t ORDER BY id")
    assert [d[0] for d in cur.description] == ["id", "n"]
    assert cur.fetchall() == [("1", "a"), ("2", None)]
    with pytest.raises(pgarbor.Error) as ei:
        conn.execute("INSERT INTO t VALUES (1,'dup')")
    assert ei.value.sqlstate == "23505"
    # session is still usable after an error
    assert conn.execute("SELECT count(*) FROM t").fetchone() == ("2",)
    conn.close()

    conn = pgarbor.connect(path, create=False)
    assert conn.execute("SELECT n FROM t WHERE id = 1").fetchall() == [("a",)]
    conn.close()


def test_transaction_status_lifecycle(tmp_path):
    import pgarbor

    conn = pgarbor.connect(str(tmp_path / "txn.pga"))
    conn.execute("CREATE TABLE t(id int primary key)")
    # before BEGIN
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE == "idle"
    # a failed autocommit statement does not leave a transaction open
    with pytest.raises(pgarbor.Error):
        conn.execute("SELECT 1/0")
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE
    # after BEGIN
    conn.execute("BEGIN")
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INTRANS == "intrans"
    conn.execute("INSERT INTO t VALUES (1)")
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INTRANS
    # after a failed statement inside the block
    with pytest.raises(pgarbor.Error) as ei:
        conn.execute("INSERT INTO t VALUES (1)")
    assert ei.value.sqlstate == "23505"
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INERROR == "inerror"
    with pytest.raises(pgarbor.Error) as ei:
        conn.execute("SELECT 1")
    assert ei.value.sqlstate == "25P02"
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INERROR
    # after ROLLBACK
    conn.execute("ROLLBACK")
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE
    assert conn.execute("SELECT count(*) FROM t").fetchone() == ("0",)
    # after close
    conn.close()
    with pytest.raises(pgarbor.Error) as ei:
        conn.transaction_status
    assert ei.value.sqlstate == "08003"


def test_transaction_status_commit_paths_and_savepoint_recovery(tmp_path):
    import pgarbor

    path = str(tmp_path / "txnend.pga")
    conn = pgarbor.connect(path)
    conn.execute("CREATE TABLE t(id int primary key)")
    # COMMIT of a healthy block: intrans -> idle, row persisted
    conn.execute("BEGIN")
    conn.execute("INSERT INTO t VALUES (1)")
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INTRANS
    assert conn.execute("COMMIT").statusmessage == "COMMIT"
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE
    # COMMIT of a failed block rolls back (PG reports tag ROLLBACK) and returns to idle
    conn.execute("BEGIN")
    conn.execute("INSERT INTO t VALUES (2)")
    with pytest.raises(pgarbor.Error) as ei:
        conn.execute("INSERT INTO t VALUES (1)")
    assert ei.value.sqlstate == "23505"
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INERROR
    assert conn.execute("COMMIT").statusmessage == "ROLLBACK"
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE
    # ROLLBACK TO SAVEPOINT recovers a failed block: inerror -> intrans
    conn.execute("BEGIN")
    conn.execute("INSERT INTO t VALUES (3)")
    conn.execute("SAVEPOINT a")
    with pytest.raises(pgarbor.Error):
        conn.execute("INSERT INTO t VALUES (3)")
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INERROR
    assert conn.execute("ROLLBACK TO SAVEPOINT a").statusmessage == "ROLLBACK"
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INTRANS
    conn.execute("COMMIT")
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE
    # an error later in a multi-statement string leaves the explicit block failed
    with pytest.raises(pgarbor.Error) as ei:
        conn.execute("BEGIN; INSERT INTO t VALUES (4); SELECT 1/0")
    assert ei.value.sqlstate == "22012"
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_INERROR
    conn.execute("ROLLBACK")
    assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE
    conn.close()

    # data integrity: only the committed rows survive a reopen
    with pgarbor.connect(path, create=False) as conn:
        assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE
        assert conn.execute("SELECT id FROM t ORDER BY id").fetchall() == [("1",), ("3",)]
    # leaving the context manager closes the session; status must raise, not report a state
    with pytest.raises(pgarbor.Error) as ei:
        conn.transaction_status
    assert ei.value.sqlstate == "08003"


def test_transaction_status_surfaces_ffi_error(tmp_path, monkeypatch):
    import pgarbor

    with pgarbor.connect(str(tmp_path / "txnerr.pga")) as conn:
        lib = pgarbor._load()
        # pga_txn_status returns 0 on error; the accessor must raise, never map 0 to a state.
        monkeypatch.setattr(lib, "pga_txn_status", lambda session: 0)
        with pytest.raises(pgarbor.Error):
            conn.transaction_status
        # unexpected non-zero codes are rejected explicitly too
        monkeypatch.setattr(lib, "pga_txn_status", lambda session: ord("X"))
        with pytest.raises(pgarbor.Error) as ei:
            conn.transaction_status
        assert ei.value.sqlstate == "XX000"
        monkeypatch.undo()
        assert conn.transaction_status == pgarbor.TRANSACTION_STATUS_IDLE


def test_transaction_status_unknown_session_raises(tmp_path):
    import pgarbor

    with pgarbor.connect(str(tmp_path / "txnbad.pga")) as conn:
        bogus = pgarbor.Connection(conn._db, (1 << 63) | 0x5EED)
        with pytest.raises(pgarbor.Error) as ei:
            bogus.transaction_status
        assert ei.value.sqlstate == "08003"  # engine: invalid session handle
        bogus._session = 0  # never close the real db handle through the bogus wrapper
        bogus._db = 0


def test_branches(tmp_path):
    import pgarbor

    with pgarbor.connect(str(tmp_path / "b.pga")) as conn:
        conn.execute("CREATE TABLE t(id int)")
        conn.create_branch("feature", "main")
        assert "feature" in conn.branches()
