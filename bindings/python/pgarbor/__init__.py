"""Minimal DB-API-like ctypes binding over the PGArbor C ABI (include/pgarbor.h).

    import pgarbor
    conn = pgarbor.connect("dev.pga")
    cur = conn.execute("SELECT 1 AS one")
    cur.fetchall()   # [('1',)]   (values are PG text-format strings; NULL is None)

Handles are bound to the creating thread by the engine: use a connection from one thread only.
"""
from __future__ import annotations

import ctypes
import json
import os
import re
import sys
import threading
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Iterator, Sequence
from urllib.parse import quote, unquote

# PEP 249 (DB-API 2.0) module globals.
apilevel = "2.0"
threadsafety = 1  # Threads may share the module, not connections.
paramstyle = "numeric"  # Positional $1, $2, ... parameters.

__all__ = [
    "apilevel",
    "threadsafety",
    "paramstyle",
    "connect",
    "aconnect",
    "branch_url",
    "parse_pgarbor_url",
    "PgarborURL",
    "sqlalchemy_url",
    "Connection",
    "AsyncConnection",
    "EphemeralBranch",
    "Cursor",
    "Warning",
    "Error",
    "InterfaceError",
    "DatabaseError",
    "DataError",
    "OperationalError",
    "IntegrityError",
    "InternalError",
    "ProgrammingError",
    "NotSupportedError",
    "version",
    "TRANSACTION_STATUS_IDLE",
    "TRANSACTION_STATUS_INTRANS",
    "TRANSACTION_STATUS_INERROR",
]

PGA_OPEN_CREATE = 1
PGA_OPEN_READONLY = 2
PGA_OPEN_MEMORY = 4

# Values of Connection.transaction_status (PostgreSQL ReadyForQuery 'I' / 'T' / 'E').
TRANSACTION_STATUS_IDLE = "idle"        # not inside a transaction block
TRANSACTION_STATUS_INTRANS = "intrans"  # inside a transaction block (after BEGIN)
TRANSACTION_STATUS_INERROR = "inerror"  # inside a failed transaction block

_TXN_STATUS = {
    ord("I"): TRANSACTION_STATUS_IDLE,
    ord("T"): TRANSACTION_STATUS_INTRANS,
    ord("E"): TRANSACTION_STATUS_INERROR,
}

_ephemeral_lock = threading.Lock()
_ephemeral_seq = 0
_BRANCH_OPT_RE = re.compile(r"(?:^|\s)-c(?:\s+|)pgarbor\.branch=\S+")


class Warning(Exception):  # noqa: A001 - PEP 249 standard name
    """PEP 249 warning exception."""


class Error(Exception):
    """Database error. ``sqlstate`` is the 5-character SQLSTATE."""

    def __init__(self, sqlstate: str, message: str, detail: str | None = None, hint: str | None = None):
        super().__init__(f"{sqlstate}: {message}")
        self.sqlstate = sqlstate
        self.pgcode = sqlstate
        self.message = message
        self.detail = detail
        self.hint = hint


class InterfaceError(Error):
    """Error related to the database interface rather than the database itself."""


class DatabaseError(Error):
    """Error related to the database."""


class DataError(DatabaseError):
    """Error due to problems with processed data (class 22)."""


class OperationalError(DatabaseError):
    """Error related to database operation or connectivity (classes 08/53/57)."""


class IntegrityError(DatabaseError):
    """Relational integrity violation (class 23)."""


class InternalError(DatabaseError):
    """Internal database error (class XX)."""


class ProgrammingError(DatabaseError):
    """SQL/programming error (classes 42/25/26/3D)."""


class NotSupportedError(DatabaseError):
    """Unsupported method or database feature (class 0A)."""


def _error_for_sqlstate(
    sqlstate: str,
    message: str,
    detail: str | None = None,
    hint: str | None = None,
) -> Error:
    cls = sqlstate[:2].upper() if sqlstate else "XX"
    if cls == "23":
        exc_type: type[Error] = IntegrityError
    elif cls == "22":
        exc_type = DataError
    elif cls in ("08", "53", "57"):
        exc_type = OperationalError
    elif cls == "0A":
        exc_type = NotSupportedError
    elif cls in ("42", "25", "26", "3D"):
        exc_type = ProgrammingError
    elif cls == "XX":
        exc_type = InternalError
    else:
        exc_type = DatabaseError
    return exc_type(sqlstate, message, detail, hint)


def _lib_name() -> str:
    if sys.platform == "darwin":
        return "libpgarbor_ffi.dylib"
    if sys.platform == "win32":
        return "pgarbor_ffi.dll"
    return "libpgarbor_ffi.so"


def _find_lib() -> str:
    env = os.environ.get("PGARBOR_LIB")
    if env:
        return env
    here = Path(__file__).resolve()
    packaged = here.with_name(_lib_name())
    if packaged.is_file():
        return str(packaged)
    for parent in here.parents:
        for profile in ("release", "debug"):
            cand = parent / "target" / profile / _lib_name()
            if cand.exists():
                return str(cand)
    return _lib_name()  # rely on the system loader


_lib = None


def _load():
    global _lib
    if _lib is not None:
        return _lib
    lib = ctypes.CDLL(_find_lib())
    c_str = ctypes.c_char_p
    c_void = ctypes.c_void_p
    u32 = ctypes.c_uint32
    u64 = ctypes.c_uint64
    lib.pga_version.restype = c_str
    for fn in ("pga_errcode", "pga_errmsg", "pga_errdetail", "pga_errhint"):
        getattr(lib, fn).restype = c_str
        getattr(lib, fn).argtypes = []
    lib.pga_open.argtypes = [c_str, u32, ctypes.POINTER(u64)]
    lib.pga_close.argtypes = [u64]
    lib.pga_session_open.argtypes = [u64, c_str, c_str, c_str, ctypes.POINTER(u64)]
    lib.pga_session_close.argtypes = [u64]
    lib.pga_exec_json.argtypes = [u64, c_str]
    lib.pga_exec_json.restype = c_void  # keep the raw pointer so we can free it
    lib.pga_exec_params_json.argtypes = [u64, c_str, u32, ctypes.POINTER(c_str)]
    lib.pga_exec_params_json.restype = c_void
    lib.pga_string_free.argtypes = [c_void]
    lib.pga_string_free.restype = None
    lib.pga_txn_status.argtypes = [u64]
    lib.pga_txn_status.restype = ctypes.c_int  # 'I', 'T' or 'E'; 0 on error
    lib.pga_cancel.argtypes = [u64]
    lib.pga_cancel.restype = ctypes.c_int
    lib.pga_branch_create.argtypes = [u64, c_str, c_str]
    lib.pga_branch_delete.argtypes = [u64, c_str]
    lib.pga_branch_list.argtypes = [u64]
    lib.pga_branch_list.restype = c_str
    lib.pga_branch_directory_json.argtypes = [u64]
    lib.pga_branch_directory_json.restype = c_void
    lib.pga_snapshot_create.argtypes = [u64, c_str, c_str]
    lib.pga_branch_from_snapshot.argtypes = [u64, c_str, c_str, c_str]
    lib.pga_branch_diff_json.argtypes = [u64, c_str, c_str]
    lib.pga_branch_diff_json.restype = c_void
    lib.pga_branch_reset.argtypes = [u64, c_str, c_str]
    lib.pga_branch_undo.argtypes = [u64, c_str, c_str, c_str]
    lib.pga_compact.argtypes = [u64]
    _lib = lib
    return lib


def _last_error() -> Error:
    lib = _load()
    dec = lambda b: b.decode("utf-8", "replace") if b else None  # noqa: E731
    return _error_for_sqlstate(
        dec(lib.pga_errcode()) or "XX000",
        dec(lib.pga_errmsg()) or "unknown error",
        dec(lib.pga_errdetail()),
        dec(lib.pga_errhint()),
    )


def _decode_owned_json(ptr: int | None) -> Any:
    lib = _load()
    if not ptr:
        raise _last_error()
    try:
        return json.loads(ctypes.string_at(ptr).decode("utf-8"))
    finally:
        lib.pga_string_free(ptr)


def _encode_param(value: Any) -> bytes | None:
    if value is None:
        return None
    if isinstance(value, bool):
        return b"true" if value else b"false"
    if isinstance(value, (bytes, bytearray, memoryview)):
        # PostgreSQL text-format bytea hex literal avoids NUL truncation and UTF-8 failures in c_char_p.
        return b"\\x" + bytes(value).hex().encode("ascii")
    return str(value).encode("utf-8")


def _next_ephemeral_name(prefix: str = "ephemeral") -> str:
    global _ephemeral_seq
    if not prefix or prefix.startswith("-") or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in prefix):
        raise ValueError(f"invalid ephemeral branch prefix: {prefix!r}")
    with _ephemeral_lock:
        _ephemeral_seq += 1
        seq = _ephemeral_seq
    return f"{prefix}-{os.getpid()}-{seq}"


def branch_url(base_url: str, branch: str, *, mode: str = "dbname") -> str:
    """Rewrite a PostgreSQL URL to route to ``branch`` using Wave 30 wire routing.

    By default appends ``%40branch`` to the database name path component. Passing
    ``mode="options"`` emits ``?options=-c%20pgarbor.branch%3DNAME`` with ``=``
    percent-encoded as ``%3D`` for strict libpq URI parsing.
    """
    if not base_url:
        raise ValueError("base_url must be a non-empty string")
    if not branch:
        raise ValueError("branch must be a non-empty string")
    if mode not in ("dbname", "options"):
        raise ValueError(f"unsupported branch_url mode: {mode!r}")

    without_hash, hash_sep, fragment = base_url.partition("#")
    hash_part = f"{hash_sep}{fragment}"
    without_query, _, query = without_hash.partition("?")
    scheme_idx = without_query.find("://")
    if scheme_idx < 0:
        raise ValueError("invalid PostgreSQL URL: missing scheme separator '://'")
    slash_idx = without_query.find("/", scheme_idx + 3)
    if slash_idx >= 0:
        authority = without_query[:slash_idx]
        raw_db = without_query[slash_idx + 1:]
    else:
        authority = without_query
        raw_db = ""
    decoded_db = unquote(raw_db) if raw_db else "postgres"
    base_db = decoded_db.rsplit("@", 1)[0] if "@" in decoded_db else decoded_db
    if not base_db:
        base_db = "postgres"
    encoded_db = quote(base_db, safe="")
    encoded_branch = quote(branch, safe="")
    if mode == "options":
        if any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in branch):
            raise ValueError(
                "branch name must not contain whitespace or control characters in options mode"
            )
        other_params: list[str] = []
        option_parts: list[str] = []
        if query:
            for part in query.split("&"):
                if not part:
                    continue
                if part.startswith("options="):
                    decoded_opt = unquote(part[len("options="):]).strip()
                    cleaned = _BRANCH_OPT_RE.sub("", decoded_opt).strip()
                    if cleaned:
                        option_parts.append(cleaned)
                else:
                    other_params.append(part)
        option_parts.append(f"-c pgarbor.branch={branch}")
        encoded_options = quote(" ".join(option_parts), safe="")
        other_params.append(f"options={encoded_options}")
        return f"{authority}/{encoded_db}?{'&'.join(other_params)}{hash_part}"
    qs = f"?{query}" if query else ""
    return f"{authority}/{encoded_db}%40{encoded_branch}{qs}{hash_part}"


def version() -> str:
    return _load().pga_version().decode()


class Cursor:
    def __init__(self, conn: "Connection"):
        self._conn = conn
        self.description = None
        self.rowcount = -1
        self.statusmessage = None
        self.arraysize = 1
        self._rows: list[tuple] = []
        self._pos = 0

    def execute(self, sql: str, params: Sequence[Any] | None = None) -> "Cursor":
        lib = _load()
        conn = self._conn
        if conn._session == 0:
            raise OperationalError("08003", "connection is closed")
        if params is None:
            ptr = lib.pga_exec_json(conn._session, sql.encode("utf-8"))
        else:
            encoded = [_encode_param(p) for p in params]
            nparams = len(encoded)
            if nparams:
                arr_type = ctypes.c_char_p * nparams
                arr = arr_type(*encoded)
            else:
                arr = None
            ptr = lib.pga_exec_params_json(conn._session, sql.encode("utf-8"), nparams, arr)
        doc = _decode_owned_json(ptr)
        # Multi-statement strings: the cursor exposes the last statement's result.
        last = doc[-1] if doc else {"columns": [], "rows": [], "tag": ""}
        self.description = [(c["name"], c["type_oid"], None, None, None, None, None) for c in last["columns"]] or None
        self._rows = [tuple(r) for r in last["rows"]]
        self._pos = 0
        self.statusmessage = last["tag"]
        tag = last["tag"].split()
        self.rowcount = int(tag[-1]) if tag and tag[-1].isdigit() else -1
        return self

    def executemany(self, sql: str, seq_of_params: Sequence[Sequence[Any]]) -> "Cursor":
        total = 0
        saw_count = False
        for params in seq_of_params:
            self.execute(sql, params)
            if self.rowcount >= 0:
                total += self.rowcount
                saw_count = True
        self.rowcount = total if saw_count else -1
        return self

    def fetchone(self):
        if self._pos >= len(self._rows):
            return None
        row = self._rows[self._pos]
        self._pos += 1
        return row

    def fetchmany(self, size: int | None = None):
        limit = self.arraysize if size is None else size
        if limit <= 0:
            return []
        rows = self._rows[self._pos:self._pos + limit]
        self._pos += len(rows)
        return rows

    def fetchall(self):
        rows = self._rows[self._pos:]
        self._pos = len(self._rows)
        return rows

    def nextset(self) -> None:
        return None

    def setinputsizes(self, sizes: Any) -> None:
        pass

    def setoutputsize(self, size: Any, column: int | None = None) -> None:
        pass

    def __iter__(self):
        return iter(self.fetchall())

    def __enter__(self) -> "Cursor":
        return self

    def __exit__(self, *exc) -> None:
        self.close()

    def close(self):
        self._rows = []
        self._pos = 0


class Connection:
    def __init__(self, db: int, session: int, *, owns_db: bool = True, branch: str = "main"):
        self._db = db
        self._session = session
        self._owns_db = owns_db
        self._branch = branch

    @property
    def branch(self) -> str:
        return self._branch

    def cursor(self) -> Cursor:
        return Cursor(self)

    def execute(self, sql: str, params: Sequence[Any] | None = None) -> Cursor:
        return self.cursor().execute(sql, params)

    def commit(self) -> None:
        """Commit the current transaction block if one is active (PEP 249)."""
        if self.transaction_status != TRANSACTION_STATUS_IDLE:
            self.execute("COMMIT")

    def rollback(self) -> None:
        """Roll back the current transaction block if one is active (PEP 249)."""
        if self.transaction_status != TRANSACTION_STATUS_IDLE:
            self.execute("ROLLBACK")

    def cancel(self) -> None:
        """Request cancellation of the active query on this session."""
        if self._session == 0:
            raise OperationalError("08003", "connection is closed")
        if _load().pga_cancel(self._session) != 0:
            raise _last_error()

    @property
    def transaction_status(self) -> str:
        """Current transaction state of the session.

        Returns one of:

        * ``TRANSACTION_STATUS_IDLE`` (``"idle"``): not in a transaction block.
        * ``TRANSACTION_STATUS_INTRANS`` (``"intrans"``): inside a transaction block (after ``BEGIN``).
        * ``TRANSACTION_STATUS_INERROR`` (``"inerror"``): inside a failed transaction block.

        Raises :class:`Error` with SQLSTATE ``08003`` if the connection is closed, and the engine's
        error if ``pga_txn_status`` reports failure (returns 0).
        """
        if self._session == 0:
            raise Error("08003", "connection is closed")
        code = _load().pga_txn_status(self._session)
        if code == 0:
            raise _last_error()
        try:
            return _TXN_STATUS[code]
        except KeyError:
            raise Error("XX000", f"unexpected transaction status code {code!r} from pga_txn_status") from None

    def _require_db(self) -> int:
        if self._db == 0:
            raise Error("08003", "connection is closed")
        return self._db

    def create_branch(self, name: str, from_branch: str = "main") -> None:
        if _load().pga_branch_create(self._require_db(), name.encode("utf-8"), from_branch.encode("utf-8")) != 0:
            raise _last_error()

    def delete_branch(self, name: str) -> None:
        if _load().pga_branch_delete(self._require_db(), name.encode("utf-8")) != 0:
            raise _last_error()

    def branches(self) -> list[str]:
        out = _load().pga_branch_list(self._require_db())
        if out is None:
            raise _last_error()
        return [b for b in out.decode("utf-8").split("\n") if b]

    def branch_directory(self) -> list[dict[str, Any]]:
        return _decode_owned_json(_load().pga_branch_directory_json(self._require_db()))

    def diff_branch(self, name: str, against: str | None = None) -> dict[str, Any]:
        against_arg = against.encode("utf-8") if against is not None else None
        return _decode_owned_json(_load().pga_branch_diff_json(self._require_db(), name.encode("utf-8"), against_arg))

    def reset_branch(self, name: str, target: str) -> None:
        if _load().pga_branch_reset(self._require_db(), name.encode("utf-8"), target.encode("utf-8")) != 0:
            raise _last_error()

    def undo_branch(self, name: str, to: str | None = None, undo_backup: str | None = None) -> None:
        to_arg = to.encode("utf-8") if to is not None else None
        backup_arg = undo_backup.encode("utf-8") if undo_backup is not None else None
        if _load().pga_branch_undo(self._require_db(), name.encode("utf-8"), to_arg, backup_arg) != 0:
            raise _last_error()

    def create_snapshot(self, branch: str, label: str) -> None:
        if _load().pga_snapshot_create(self._require_db(), branch.encode("utf-8"), label.encode("utf-8")) != 0:
            raise _last_error()

    def create_branch_from_snapshot(self, name: str, branch: str, label: str) -> None:
        if _load().pga_branch_from_snapshot(
            self._require_db(), name.encode("utf-8"), branch.encode("utf-8"), label.encode("utf-8")
        ) != 0:
            raise _last_error()

    def compact(self) -> None:
        if _load().pga_compact(self._require_db()) != 0:
            raise _last_error()

    def _open_branch_session(self, branch: str) -> "Connection":
        db = self._require_db()
        sess = ctypes.c_uint64(0)
        if _load().pga_session_open(db, branch.encode("utf-8"), None, None, ctypes.byref(sess)) != 0:
            raise _last_error()
        return Connection(db, sess.value, owns_db=False, branch=branch)

    @contextmanager
    def ephemeral_branch(
        self,
        from_branch: str = "main",
        *,
        prefix: str = "ephemeral",
        keep: bool = False,
    ) -> Iterator["EphemeralBranch"]:
        """Context manager creating a unique scratch branch deleted on exit unless kept."""
        db = self._require_db()
        name = _next_ephemeral_name(prefix)
        self.create_branch(name, from_branch)
        try:
            sess = ctypes.c_uint64(0)
            if _load().pga_session_open(db, name.encode("utf-8"), None, None, ctypes.byref(sess)) != 0:
                raise _last_error()
        except Exception:
            if not keep:
                try:
                    self.delete_branch(name)
                except Error:
                    pass
            raise
        scratch = EphemeralBranch(db, sess.value, name, keep=keep)
        try:
            yield scratch
        finally:
            try:
                scratch.close()
            finally:
                if not scratch._keep:
                    try:
                        self.delete_branch(name)
                    except Error:
                        pass

    def close(self) -> None:
        lib = _load()
        if self._session:
            lib.pga_session_close(self._session)
            self._session = 0
        if self._owns_db and self._db:
            rc = lib.pga_close(self._db)
            self._db = 0
            if rc != 0:
                raise _last_error()
        elif not self._owns_db:
            self._db = 0

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


class EphemeralBranch(Connection):
    """Scratch branch connection yielded by :meth:`Connection.ephemeral_branch`."""

    def __init__(self, db: int, session: int, name: str, *, keep: bool = False):
        super().__init__(db, session, owns_db=False, branch=name)
        self._keep = keep

    @property
    def name(self) -> str:
        return self._branch

    def diff(self, against: str | None = None) -> dict[str, Any]:
        return self.diff_branch(self._branch, against)

    def keep(self) -> str:
        """Opt out of automatic branch deletion on context exit."""
        self._keep = True
        return self._branch


def connect(path: str, *, create: bool = True, read_only: bool = False, memory: bool = False,
            branch: str = "main") -> Connection:
    lib = _load()
    flags = (PGA_OPEN_CREATE if create else 0) | (PGA_OPEN_READONLY if read_only else 0) | \
            (PGA_OPEN_MEMORY if memory else 0)
    db = ctypes.c_uint64(0)
    if lib.pga_open(os.fsencode(path), flags, ctypes.byref(db)) != 0:
        raise _last_error()
    sess = ctypes.c_uint64(0)
    if lib.pga_session_open(db.value, branch.encode("utf-8"), None, None, ctypes.byref(sess)) != 0:
        err = _last_error()
        lib.pga_close(db.value)
        raise err
    return Connection(db.value, sess.value, owns_db=True, branch=branch)


from .async_conn import AsyncConnection, aconnect  # noqa: E402
from .sqlalchemy import PgarborURL, parse_pgarbor_url, sqlalchemy_url  # noqa: E402
