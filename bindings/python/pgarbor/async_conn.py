"""Zero-dependency asyncio wrapper over PGArbor's synchronous Connection API.

PGArbor engine handles are bound to the thread that created them. Opening a connection via
:func:`aconnect` (or :meth:`AsyncConnection.open`) runs all operations for that handle on a
dedicated single-thread :class:`~concurrent.futures.ThreadPoolExecutor`, guaranteeing thread
affinity while keeping the caller's event loop non-blocking.

When wrapping an already-created or mock connection via :meth:`AsyncConnection.wrap`, calls are
dispatched with :func:`asyncio.to_thread`. Use ``wrap`` only with thread-safe objects or tests.
"""
from __future__ import annotations

import asyncio
from concurrent.futures import ThreadPoolExecutor
from contextlib import asynccontextmanager
from typing import Any, AsyncIterator, Callable, Sequence, TypeVar

T = TypeVar("T")


class AsyncCursor:
    """Async facade over a :class:`pgarbor.Cursor`."""

    def __init__(self, conn: "AsyncConnection", cursor: Any):
        self._conn = conn
        self._cursor = cursor

    @property
    def description(self):
        return self._cursor.description

    @property
    def rowcount(self) -> int:
        return self._cursor.rowcount

    @property
    def statusmessage(self) -> str | None:
        return self._cursor.statusmessage

    async def execute(self, sql: str, params: Sequence[Any] | None = None) -> "AsyncCursor":
        await self._conn._run(self._cursor.execute, sql, params)
        return self

    async def executemany(self, sql: str, seq_of_params: Sequence[Sequence[Any]]) -> "AsyncCursor":
        await self._conn._run(self._cursor.executemany, sql, seq_of_params)
        return self

    async def fetchone(self):
        return await self._conn._run(self._cursor.fetchone)

    async def fetchmany(self, size: int | None = None):
        return await self._conn._run(self._cursor.fetchmany, size)

    async def fetchall(self):
        return await self._conn._run(self._cursor.fetchall)

    async def close(self) -> None:
        await self._conn._run(self._cursor.close)

    async def __aenter__(self) -> "AsyncCursor":
        return self

    async def __aexit__(self, *exc) -> None:
        await self.close()


class AsyncConnection:
    """Zero-dependency asyncio wrapper around :class:`pgarbor.Connection`.

    Prefer :func:`aconnect` (dedicated single-thread executor) for real FFI connections because
    engine handles are thread-bound. :meth:`wrap` uses ``asyncio.to_thread`` for caller-supplied
    connections (e.g. mocks or thread-safe adapters).
    """

    def __init__(
        self,
        conn: Any,
        *,
        executor: ThreadPoolExecutor | None = None,
        owns_executor: bool = False,
    ):
        self._conn = conn
        self._executor = executor
        self._owns_executor = owns_executor
        self._closed = False

    @classmethod
    def wrap(cls, conn: Any) -> "AsyncConnection":
        """Wrap an existing connection object using ``asyncio.to_thread``."""
        return cls(conn, executor=None, owns_executor=False)

    @classmethod
    async def open(
        cls,
        path: str,
        *,
        create: bool = True,
        read_only: bool = False,
        memory: bool = False,
        branch: str = "main",
    ) -> "AsyncConnection":
        """Open a PGArbor connection on a dedicated single-thread executor."""
        from . import connect

        executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="pgarbor-async")
        loop = asyncio.get_running_loop()
        try:
            conn = await loop.run_in_executor(
                executor,
                lambda: connect(
                    path,
                    create=create,
                    read_only=read_only,
                    memory=memory,
                    branch=branch,
                ),
            )
        except Exception:
            executor.shutdown(wait=False)
            raise
        return cls(conn, executor=executor, owns_executor=True)

    async def _run(self, fn: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        if self._executor is not None:
            loop = asyncio.get_running_loop()
            return await loop.run_in_executor(self._executor, lambda: fn(*args, **kwargs))
        return await asyncio.to_thread(fn, *args, **kwargs)

    @property
    def branch(self) -> str:
        return self._conn.branch

    async def cursor(self) -> AsyncCursor:
        cur = await self._run(self._conn.cursor)
        return AsyncCursor(self, cur)

    async def execute(self, sql: str, params: Sequence[Any] | None = None) -> AsyncCursor:
        cur = await self._run(self._conn.execute, sql, params)
        return AsyncCursor(self, cur)

    async def executemany(self, sql: str, seq_of_params: Sequence[Sequence[Any]]) -> AsyncCursor:
        cur = await self.cursor()
        await cur.executemany(sql, seq_of_params)
        return cur

    async def commit(self) -> None:
        await self._run(self._conn.commit)

    async def rollback(self) -> None:
        await self._run(self._conn.rollback)

    async def cancel(self) -> None:
        await self._run(self._conn.cancel)

    async def transaction_status(self) -> str:
        return await self._run(lambda: self._conn.transaction_status)

    async def create_branch(self, name: str, from_branch: str = "main") -> None:
        await self._run(self._conn.create_branch, name, from_branch)

    async def delete_branch(self, name: str) -> None:
        await self._run(self._conn.delete_branch, name)

    async def branches(self) -> list[str]:
        return await self._run(self._conn.branches)

    async def branch_directory(self) -> list[dict[str, Any]]:
        return await self._run(self._conn.branch_directory)

    async def diff_branch(self, name: str, against: str | None = None) -> dict[str, Any]:
        return await self._run(self._conn.diff_branch, name, against)

    async def reset_branch(self, name: str, target: str) -> None:
        await self._run(self._conn.reset_branch, name, target)

    async def undo_branch(
        self,
        name: str,
        to: str | None = None,
        undo_backup: str | None = None,
    ) -> None:
        await self._run(self._conn.undo_branch, name, to, undo_backup)

    async def create_snapshot(self, branch: str, label: str) -> None:
        await self._run(self._conn.create_snapshot, branch, label)

    async def create_branch_from_snapshot(self, name: str, branch: str, label: str) -> None:
        await self._run(self._conn.create_branch_from_snapshot, name, branch, label)

    async def compact(self) -> None:
        await self._run(self._conn.compact)

    @asynccontextmanager
    async def ephemeral_branch(
        self,
        from_branch: str = "main",
        *,
        prefix: str = "ephemeral",
        keep: bool = False,
    ) -> AsyncIterator["AsyncConnection"]:
        """Async context manager creating a scratch branch on the same executor thread."""
        from . import _next_ephemeral_name

        name = _next_ephemeral_name(prefix)
        await self.create_branch(name, from_branch)
        try:
            child_sync = await self._run(self._conn._open_branch_session, name)
        except Exception:
            if not keep:
                try:
                    await self.delete_branch(name)
                except Exception:
                    pass
            raise
        child = AsyncConnection(child_sync, executor=self._executor, owns_executor=False)
        kept = keep
        try:
            yield child
        finally:
            try:
                await child.close()
            finally:
                if not kept:
                    try:
                        await self.delete_branch(name)
                    except Exception:
                        pass

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        try:
            await self._run(self._conn.close)
        finally:
            if self._owns_executor and self._executor is not None:
                self._executor.shutdown(wait=True)
                self._executor = None

    async def __aenter__(self) -> "AsyncConnection":
        return self

    async def __aexit__(self, *exc) -> None:
        await self.close()


async def aconnect(
    path: str,
    *,
    create: bool = True,
    read_only: bool = False,
    memory: bool = False,
    branch: str = "main",
) -> AsyncConnection:
    """Open an :class:`AsyncConnection` backed by a dedicated single-thread executor."""
    return await AsyncConnection.open(
        path,
        create=create,
        read_only=read_only,
        memory=memory,
        branch=branch,
    )
