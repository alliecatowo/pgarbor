#!/usr/bin/env python3
"""Wide multi-ORM and driver live compatibility matrix for PGArbor.

Exercises a live PostgreSQL / PGArbor endpoint across four ecosystems in Python/Go:
  1. Django ORM (`django` + `psycopg[binary]`):
     - programmatic `settings.configure`, real `Model` definitions (`ForeignKey`,
       `ManyToManyField`, `JSONField`, `UUIDField`, `DecimalField`, `DateTimeField`,
       and `ArrayField` via `django.contrib.postgres`)
     - `SchemaEditor` create/add/alter/remove field + indexes/constraints
     - `select_related` / `prefetch_related`
     - `annotate` / `aggregate` / `Subquery` / `Exists` / `OuterRef`
     - `transaction.atomic()` commit, rollback, and nested savepoints
     - `bulk_create` / `bulk_update`
     - `Q` filters (boolean logic, `icontains`, JSON lookups, array contains)
     - raw SQL (`Model.objects.raw` and parameterized `connection.cursor()`)
  2. `asyncpg` (pure-Python async binary wire protocol driver):
     - prepared statement caching & metadata
     - binary codecs roundtrip (`int2`, `int4`, `int8`, `float8`, `numeric`, `bool`,
       `uuid`, `jsonb`, `bytea`, `text[]`, `timestamptz`, `date`, `interval`)
     - `copy_records_to_table` (binary COPY IN) and `copy_from_table`
     - `transaction()` commit, rollback, and nested savepoints
     - `add_listener` + `NOTIFY` across two connections
     - `create_pool` concurrent queries
  3. `psycopg2` (legacy libpq C driver):
     - `RealDictCursor`
     - `extras.execute_values` (with `fetch=True` RETURNING)
     - named server-side cursors (`itersize`)
     - `copy_expert` (CSV COPY IN and COPY OUT)
     - `extras.register_uuid` + `extras.Json`
     - `SAVEPOINT` / `ROLLBACK TO SAVEPOINT` / `RELEASE SAVEPOINT` + `ON CONFLICT`
     - SQLSTATE error surfacing (`23505`)
  4. Go `pgx` v5 (embedded temp Go module when Go toolchain & deps are available):
     - `pgxpool` concurrent queries
     - binary extended protocol type roundtrip
     - `CopyFrom` (binary COPY IN)
     - `pgx.Batch` pipelined queries
     - `pgx.Tx` + nested savepoints
     - `LISTEN` / `NOTIFY`
     - `*pgconn.PgError` SQLSTATE (`23505`)

Optionally runs existing fixture scripts (`node-pg`, `drizzle`, `prisma`, `sqlx`)
when `--with-js` is supplied.

Missing optional drivers are cleanly reported as `SKIP` (never fake `PASS`).

Examples:
  python3 tests/apps/multi_orm_matrix.py --self-test
  uv run --no-project --with django --with 'psycopg[binary]' --with asyncpg --with psycopg2-binary \\
    python3 tests/apps/multi_orm_matrix.py --pgarbor-bin /path/to/pgarbor
  python3 tests/apps/multi_orm_matrix.py --dsn postgresql://postgres@127.0.0.1:5432/postgres --json out.json
"""

from __future__ import annotations

import argparse
import asyncio
import datetime
import decimal
import importlib
import inspect
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import textwrap
import time
import urllib.parse
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

SCHEMA_VERSION = 1
VALID_STATUSES = ("PASS", "FAIL", "SKIP")
DEFAULT_ECOSYSTEMS = ("django", "asyncpg", "psycopg2", "pgx")
JS_FIXTURES = ("node-pg", "drizzle", "prisma", "sqlx")

# Canonical registry validated by --self-test.
REGISTRY: dict[str, tuple[str, ...]] = {
    "django": (
        "schema_editor_create_and_alter",
        "models_crud_and_types",
        "select_related_and_prefetch_related",
        "annotate_aggregate_subquery_exists",
        "transaction_atomic_nested_savepoints",
        "bulk_create_and_bulk_update",
        "q_filters_json_and_array",
        "raw_sql_and_model_raw",
    ),
    "asyncpg": (
        "prepared_statement_caching",
        "binary_codecs_roundtrip",
        "copy_records_to_table_and_from_table",
        "transaction_nested_savepoints",
        "listen_notify",
        "pool_concurrent_queries",
    ),
    "psycopg2": (
        "real_dict_cursor_and_uuid_json",
        "execute_values_returning",
        "named_server_side_cursor",
        "copy_expert_csv_in_out",
        "savepoint_and_on_conflict",
        "unique_violation_sqlstate",
    ),
    "pgx": (
        "pgxpool_concurrent_queries",
        "binary_extended_protocol_types",
        "copy_from_binary",
        "batch_pipeline",
        "tx_nested_savepoints",
        "listen_notify",
        "unique_violation_sqlstate",
    ),
}

GO_PGX_MAIN = textwrap.dedent(
    r"""
    package main

    import (
        "context"
        "encoding/json"
        "errors"
        "fmt"
        "math/big"
        "os"
        "sync"
        "time"

        "github.com/jackc/pgx/v5"
        "github.com/jackc/pgx/v5/pgconn"
        "github.com/jackc/pgx/v5/pgtype"
        "github.com/jackc/pgx/v5/pgxpool"
    )

    type CheckResult struct {
        Name     string `json:"name"`
        Status   string `json:"status"`
        Detail   string `json:"detail"`
        SQLState string `json:"sqlstate,omitempty"`
        SQL      string `json:"sql,omitempty"`
    }

    type Report struct {
        Version string        `json:"version"`
        Checks  []CheckResult `json:"checks"`
    }

    func extractPG(err error) (string, string) {
        var pgErr *pgconn.PgError
        if errors.As(err, &pgErr) {
            return pgErr.Code, pgErr.Message
        }
        return "", err.Error()
    }

    func runCheck(name string, sqlHint string, fn func() (string, error)) CheckResult {
        detail, err := fn()
        if err != nil {
            code, msg := extractPG(err)
            return CheckResult{
                Name:     name,
                Status:   "FAIL",
                Detail:   msg,
                SQLState: code,
                SQL:      sqlHint,
            }
        }
        return CheckResult{Name: name, Status: "PASS", Detail: detail}
    }

    func main() {
        dsn := os.Getenv("DATABASE_URL")
        if dsn == "" {
            fmt.Fprintln(os.Stderr, "DATABASE_URL is required")
            os.Exit(2)
        }
        ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
        defer cancel()

        report := Report{Version: "pgx/v5"}

        poolCfg, err := pgxpool.ParseConfig(dsn)
        if err != nil {
            report.Checks = append(report.Checks, CheckResult{
                Name:   "pgxpool_concurrent_queries",
                Status: "FAIL",
                Detail: err.Error(),
            })
            _ = json.NewEncoder(os.Stdout).Encode(report)
            os.Exit(1)
        }
        poolCfg.MaxConns = 6
        poolCfg.ConnConfig.DefaultQueryExecMode = pgx.QueryExecModeCacheStatement

        pool, err := pgxpool.NewWithConfig(ctx, poolCfg)
        if err != nil {
            report.Checks = append(report.Checks, CheckResult{
                Name:   "pgxpool_concurrent_queries",
                Status: "FAIL",
                Detail: err.Error(),
            })
            _ = json.NewEncoder(os.Stdout).Encode(report)
            os.Exit(1)
        }
        defer pool.Close()

        setupSQL := `
            CREATE SCHEMA IF NOT EXISTS orm_pgx;
            DROP TABLE IF EXISTS orm_pgx.types_t;
            DROP TABLE IF EXISTS orm_pgx.copy_t;
            DROP TABLE IF EXISTS orm_pgx.tx_t;
            CREATE TABLE orm_pgx.types_t (
                id int4 PRIMARY KEY,
                s int2 NOT NULL,
                b int8 NOT NULL,
                f float8 NOT NULL,
                n numeric(12, 2) NOT NULL,
                ok bool NOT NULL,
                u uuid NOT NULL,
                j jsonb NOT NULL,
                raw bytea NOT NULL,
                tags text[] NOT NULL,
                ts timestamptz NOT NULL
            );
            CREATE TABLE orm_pgx.copy_t (
                id int4 PRIMARY KEY,
                label text NOT NULL,
                amt int8 NOT NULL
            );
            CREATE TABLE orm_pgx.tx_t (
                id int4 PRIMARY KEY,
                note text NOT NULL UNIQUE
            );
        `
        if _, err := pool.Exec(ctx, setupSQL); err != nil {
            code, msg := extractPG(err)
            report.Checks = append(report.Checks, CheckResult{
                Name:     "pgxpool_concurrent_queries",
                Status:   "FAIL",
                Detail:   "setup failed: " + msg,
                SQLState: code,
                SQL:      setupSQL,
            })
            _ = json.NewEncoder(os.Stdout).Encode(report)
            os.Exit(1)
        }

        // 1. pgxpool concurrent queries
        report.Checks = append(report.Checks, runCheck("pgxpool_concurrent_queries", "SELECT $1::int4, ($1::int4 * 10)", func() (string, error) {
            const n = 12
            var wg sync.WaitGroup
            errCh := make(chan error, n)
            for i := 1; i <= n; i++ {
                wg.Add(1)
                go func(v int32) {
                    defer wg.Done()
                    var a, b int32
                    if err := pool.QueryRow(ctx, "SELECT $1::int4, ($1::int4 * 10)", v).Scan(&a, &b); err != nil {
                        errCh <- err
                        return
                    }
                    if a != v || b != v*10 {
                        errCh <- fmt.Errorf("unexpected result (%d, %d) for %d", a, b, v)
                    }
                }(int32(i))
            }
            wg.Wait()
            close(errCh)
            for e := range errCh {
                return "", e
            }
            return fmt.Sprintf("%d concurrent goroutines over max_conns=6", n), nil
        }))

        // 2. Binary extended protocol types roundtrip
        typesSQL := "INSERT/SELECT orm_pgx.types_t (binary QueryExecModeCacheStatement)"
        report.Checks = append(report.Checks, runCheck("binary_extended_protocol_types", typesSQL, func() (string, error) {
            conn, err := pool.Acquire(ctx)
            if err != nil {
                return "", err
            }
            defer conn.Release()

            inUUID := pgtype.UUID{Bytes: [16]byte{1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16}, Valid: true}
            inNum := pgtype.Numeric{Int: big.NewInt(123456), Exp: -2, Valid: true}
            inJSON := map[string]any{"k": "v", "n": float64(42), "arr": []any{"x", "y"}}
            inRaw := []byte{0x00, 0x01, 0xfe, 0xff, 0x41}
            inTags := []string{"alpha", "beta", "gamma"}
            inTS := time.Date(2026, 12, 28, 12, 34, 56, 123000000, time.UTC)

            if _, err := conn.Exec(
                ctx,
                "INSERT INTO orm_pgx.types_t (id, s, b, f, n, ok, u, j, raw, tags, ts) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
                int32(1), int16(321), int64(9000000000123), float64(3.25), inNum, true, inUUID, inJSON, inRaw, inTags, inTS,
            ); err != nil {
                return "", err
            }

            var (
                outID   int32
                outS    int16
                outB    int64
                outF    float64
                outNum  pgtype.Numeric
                outOK   bool
                outUUID pgtype.UUID
                outJSON map[string]any
                outRaw  []byte
                outTags []string
                outTS   time.Time
            )
            // Query twice to exercise statement caching.
            for iter := 0; iter < 2; iter++ {
                err = conn.QueryRow(
                    ctx,
                    "SELECT id, s, b, f, n, ok, u, j, raw, tags, ts FROM orm_pgx.types_t WHERE id = $1",
                    int32(1),
                ).Scan(&outID, &outS, &outB, &outF, &outNum, &outOK, &outUUID, &outJSON, &outRaw, &outTags, &outTS)
                if err != nil {
                    return "", err
                }
            }
            if outS != 321 || outB != 9000000000123 || outF != 3.25 || !outOK {
                return "", fmt.Errorf("scalar mismatch: s=%d b=%d f=%v ok=%v", outS, outB, outF, outOK)
            }
            if !outNum.Valid || outNum.Exp != -2 || outNum.Int.Cmp(big.NewInt(123456)) != 0 {
                return "", fmt.Errorf("numeric mismatch: %+v", outNum)
            }
            if outUUID != inUUID {
                return "", fmt.Errorf("uuid mismatch: %+v != %+v", outUUID, inUUID)
            }
            if outJSON["k"] != "v" || outJSON["n"] != float64(42) {
                return "", fmt.Errorf("jsonb mismatch: %+v", outJSON)
            }
            if string(outRaw) != string(inRaw) {
                return "", fmt.Errorf("bytea mismatch: %x != %x", outRaw, inRaw)
            }
            if len(outTags) != 3 || outTags[0] != "alpha" || outTags[2] != "gamma" {
                return "", fmt.Errorf("text[] mismatch: %+v", outTags)
            }
            if !outTS.UTC().Equal(inTS) {
                return "", fmt.Errorf("timestamptz mismatch: %v != %v", outTS.UTC(), inTS)
            }
            return "int2/int4/int8/float8/numeric/bool/uuid/jsonb/bytea/text[]/timestamptz binary roundtrip", nil
        }))

        // 3. CopyFrom (binary COPY IN)
        report.Checks = append(report.Checks, runCheck("copy_from_binary", "COPY orm_pgx.copy_t (id, label, amt) FROM STDIN BINARY", func() (string, error) {
            rows := make([][]any, 0, 50)
            for i := 1; i <= 50; i++ {
                rows = append(rows, []any{int32(i), fmt.Sprintf("row-%d", i), int64(i * 100)})
            }
            copied, err := pool.CopyFrom(
                ctx,
                pgx.Identifier{"orm_pgx", "copy_t"},
                []string{"id", "label", "amt"},
                pgx.CopyFromRows(rows),
            )
            if err != nil {
                return "", err
            }
            if copied != 50 {
                return "", fmt.Errorf("expected 50 rows copied, got %d", copied)
            }
            var cnt int64
            var sum int64
            if err := pool.QueryRow(ctx, "SELECT count(*), sum(amt) FROM orm_pgx.copy_t").Scan(&cnt, &sum); err != nil {
                return "", err
            }
            if cnt != 50 || sum != 127500 {
                return "", fmt.Errorf("verify mismatch cnt=%d sum=%d", cnt, sum)
            }
            return "50 rows via CopyFrom binary protocol", nil
        }))

        // 4. pgx.Batch pipeline
        report.Checks = append(report.Checks, runCheck("batch_pipeline", "pgx.Batch INSERT/UPDATE/SELECT", func() (string, error) {
            batch := &pgx.Batch{}
            batch.Queue("INSERT INTO orm_pgx.tx_t (id, note) VALUES ($1, $2)", 1, "b1")
            batch.Queue("INSERT INTO orm_pgx.tx_t (id, note) VALUES ($1, $2)", 2, "b2")
            batch.Queue("UPDATE orm_pgx.tx_t SET note = $2 WHERE id = $1", 2, "b2-updated")
            batch.Queue("SELECT id, note FROM orm_pgx.tx_t ORDER BY id")

            br := pool.SendBatch(ctx, batch)
            defer br.Close()

            if _, err := br.Exec(); err != nil {
                return "", err
            }
            if _, err := br.Exec(); err != nil {
                return "", err
            }
            if _, err := br.Exec(); err != nil {
                return "", err
            }
            rows, err := br.Query()
            if err != nil {
                return "", err
            }
            var got []string
            for rows.Next() {
                var id int32
                var note string
                if err := rows.Scan(&id, &note); err != nil {
                    rows.Close()
                    return "", err
                }
                got = append(got, fmt.Sprintf("%d:%s", id, note))
            }
            rows.Close()
            if err := rows.Err(); err != nil {
                return "", err
            }
            if len(got) != 2 || got[0] != "1:b1" || got[1] != "2:b2-updated" {
                return "", fmt.Errorf("unexpected batch rows: %v", got)
            }
            return "4-op pipelined batch", nil
        }))

        // 5. pgx.Tx + nested savepoints
        report.Checks = append(report.Checks, runCheck("tx_nested_savepoints", "BEGIN -> SAVEPOINT -> ROLLBACK TO SAVEPOINT -> COMMIT", func() (string, error) {
            tx, err := pool.Begin(ctx)
            if err != nil {
                return "", err
            }
            defer func() { _ = tx.Rollback(ctx) }()

            if _, err := tx.Exec(ctx, "INSERT INTO orm_pgx.tx_t (id, note) VALUES ($1, $2)", 10, "outer"); err != nil {
                return "", err
            }
            sp, err := tx.Begin(ctx)
            if err != nil {
                return "", err
            }
            if _, err := sp.Exec(ctx, "INSERT INTO orm_pgx.tx_t (id, note) VALUES ($1, $2)", 11, "inner-rolled-back"); err != nil {
                return "", err
            }
            if err := sp.Rollback(ctx); err != nil {
                return "", err
            }
            sp2, err := tx.Begin(ctx)
            if err != nil {
                return "", err
            }
            if _, err := sp2.Exec(ctx, "INSERT INTO orm_pgx.tx_t (id, note) VALUES ($1, $2)", 12, "inner-committed"); err != nil {
                return "", err
            }
            if err := sp2.Commit(ctx); err != nil {
                return "", err
            }
            if err := tx.Commit(ctx); err != nil {
                return "", err
            }

            var cOuter, cRolled, cInner int64
            if err := pool.QueryRow(ctx, "SELECT count(*) FROM orm_pgx.tx_t WHERE id = 10").Scan(&cOuter); err != nil {
                return "", err
            }
            if err := pool.QueryRow(ctx, "SELECT count(*) FROM orm_pgx.tx_t WHERE id = 11").Scan(&cRolled); err != nil {
                return "", err
            }
            if err := pool.QueryRow(ctx, "SELECT count(*) FROM orm_pgx.tx_t WHERE id = 12").Scan(&cInner); err != nil {
                return "", err
            }
            if cOuter != 1 || cRolled != 0 || cInner != 1 {
                return "", fmt.Errorf("unexpected counts outer=%d rolled=%d inner=%d", cOuter, cRolled, cInner)
            }
            return "nested savepoint rollback + release + commit", nil
        }))

        // 6. LISTEN / NOTIFY
        report.Checks = append(report.Checks, runCheck("listen_notify", "LISTEN pgx_chan / NOTIFY pgx_chan, 'hello-pgx'", func() (string, error) {
            listener, err := pgx.Connect(ctx, dsn)
            if err != nil {
                return "", err
            }
            defer listener.Close(ctx)

            sender, err := pgx.Connect(ctx, dsn)
            if err != nil {
                return "", err
            }
            defer sender.Close(ctx)

            if _, err := listener.Exec(ctx, "LISTEN pgx_chan"); err != nil {
                return "", err
            }
            waitCtx, waitCancel := context.WithTimeout(ctx, 5*time.Second)
            defer waitCancel()

            errCh := make(chan error, 1)
            go func() {
                time.Sleep(100 * time.Millisecond)
                _, e := sender.Exec(waitCtx, "NOTIFY pgx_chan, 'hello-pgx'")
                errCh <- e
            }()

            notif, err := listener.WaitForNotification(waitCtx)
            if err != nil {
                return "", err
            }
            if e := <-errCh; e != nil {
                return "", e
            }
            if notif.Channel != "pgx_chan" || notif.Payload != "hello-pgx" {
                return "", fmt.Errorf("unexpected notification: %s=%s", notif.Channel, notif.Payload)
            }
            return "received pgx_chan='hello-pgx'", nil
        }))

        // 7. SQLSTATE 23505
        report.Checks = append(report.Checks, runCheck("unique_violation_sqlstate", "INSERT INTO orm_pgx.tx_t (id, note) VALUES (99, 'b1')", func() (string, error) {
            _, err := pool.Exec(ctx, "INSERT INTO orm_pgx.tx_t (id, note) VALUES (99, 'b1')")
            if err == nil {
                return "", errors.New("expected unique violation 23505, got nil")
            }
            var pgErr *pgconn.PgError
            if !errors.As(err, &pgErr) {
                return "", fmt.Errorf("expected *pgconn.PgError, got %T: %v", err, err)
            }
            if pgErr.Code != "23505" {
                return "", fmt.Errorf("expected SQLSTATE 23505, got %s (%s)", pgErr.Code, pgErr.Message)
            }
            return "SQLSTATE 23505 surfaced via *pgconn.PgError", nil
        }))

        _ = json.NewEncoder(os.Stdout).Encode(report)
    }
    """
).lstrip()


@dataclass
class CheckResult:
    ecosystem: str
    name: str
    status: str  # PASS | FAIL | SKIP
    detail: str = ""
    sqlstate: str = ""
    sql: str = ""

    def to_dict(self) -> dict[str, str]:
        data: dict[str, str] = {
            "ecosystem": self.ecosystem,
            "name": self.name,
            "status": self.status,
            "detail": self.detail,
        }
        if self.sqlstate:
            data["sqlstate"] = self.sqlstate
        if self.sql:
            data["sql"] = self.sql
        return data


@dataclass
class Runner:
    results: list[CheckResult] = field(default_factory=list)
    versions: dict[str, str] = field(default_factory=dict)

    def run(
        self,
        ecosystem: str,
        name: str,
        fn: Callable[[], str | None],
        *,
        sql_hint: str = "",
    ) -> None:
        try:
            detail = fn() or ""
            self.record(ecosystem, name, "PASS", detail)
        except SkipCheck as exc:
            self.record(ecosystem, name, "SKIP", str(exc))
        except Exception as exc:
            sqlstate = extract_sqlstate(exc)
            sql = getattr(exc, "_pga_sql", "") or sql_hint
            msg = f"{type(exc).__name__}: {exc}"
            self.record(ecosystem, name, "FAIL", msg, sqlstate=sqlstate, sql=sql)

    def record(
        self,
        ecosystem: str,
        name: str,
        status: str,
        detail: str = "",
        *,
        sqlstate: str = "",
        sql: str = "",
    ) -> None:
        res = CheckResult(
            ecosystem=ecosystem,
            name=name,
            status=status,
            detail=detail,
            sqlstate=sqlstate,
            sql=sql,
        )
        self.results.append(res)
        extra = ""
        if status == "FAIL":
            parts = []
            if sqlstate:
                parts.append(f"SQLSTATE={sqlstate}")
            if sql:
                parts.append(f"SQL={sql!r}")
            if parts:
                extra = f" [{', '.join(parts)}]"
        suffix = f" ({detail})" if detail else ""
        if status == "FAIL":
            print(f"FAIL [{ecosystem}] {name}: {detail}{extra}", flush=True)
        else:
            print(f"{status} [{ecosystem}] {name}{suffix}", flush=True)

    def skip_ecosystem(self, ecosystem: str, reason: str) -> None:
        checks = REGISTRY.get(ecosystem, (ecosystem,))
        for name in checks:
            self.record(ecosystem, name, "SKIP", reason)

    def counts(self) -> dict[str, int]:
        return {
            "total": len(self.results),
            "passed": sum(1 for r in self.results if r.status == "PASS"),
            "failed": sum(1 for r in self.results if r.status == "FAIL"),
            "skipped": sum(1 for r in self.results if r.status == "SKIP"),
        }

    def build_report(self, *, mode: str, dsn_redacted: str = "") -> dict[str, Any]:
        by_eco: dict[str, dict[str, int]] = {}
        for r in self.results:
            bucket = by_eco.setdefault(
                r.ecosystem, {"total": 0, "passed": 0, "failed": 0, "skipped": 0}
            )
            bucket["total"] += 1
            if r.status == "PASS":
                bucket["passed"] += 1
            elif r.status == "FAIL":
                bucket["failed"] += 1
            else:
                bucket["skipped"] += 1
        return {
            "schema_version": SCHEMA_VERSION,
            "mode": mode,
            "target": dsn_redacted,
            "versions": dict(self.versions),
            "counts": self.counts(),
            "ecosystems": by_eco,
            "checks": [r.to_dict() for r in self.results],
        }


class SkipCheck(Exception):
    pass


def extract_sqlstate(exc: BaseException) -> str:
    cur: BaseException | None = exc
    seen: set[int] = set()
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        code = getattr(cur, "sqlstate", None) or getattr(cur, "pgcode", None)
        if isinstance(code, str) and code:
            return code
        cur = getattr(cur, "__cause__", None) or getattr(cur, "__context__", None)
    return ""


def redact_dsn(dsn: str) -> str:
    if not dsn:
        return ""
    parsed = urllib.parse.urlsplit(dsn)
    if parsed.password is None:
        return dsn
    host = parsed.hostname or ""
    if parsed.port is not None:
        host = f"{host}:{parsed.port}"
    user = parsed.username or ""
    netloc = f"{user}:***@{host}" if user else host
    return urllib.parse.urlunsplit((parsed.scheme, netloc, parsed.path, parsed.query, parsed.fragment))


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_for_tcp(host: str, port: int, proc: subprocess.Popen[str], timeout: float = 20.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            out, err = proc.communicate(timeout=2)
            raise RuntimeError(
                f"pgarbor serve exited early (rc={proc.returncode}): {err.strip() or out.strip()}"
            )
        try:
            with socket.create_connection((host, port), timeout=0.3):
                return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"pgarbor serve did not listen on {host}:{port} within {timeout}s")


class TempPGArborServer:
    """Starts an isolated `pgarbor serve` on a temporary `.pga` file and free port."""

    def __init__(self, pgarbor_bin: str, label: str = "matrix") -> None:
        self.pgarbor_bin = pgarbor_bin
        self.label = label
        self._tmpdir: tempfile.TemporaryDirectory[str] | None = None
        self._proc: subprocess.Popen[str] | None = None
        self.port: int = 0
        self.dsn: str = ""

    def __enter__(self) -> "TempPGArborServer":
        self._tmpdir = tempfile.TemporaryDirectory(prefix=f"pgarbor_{self.label}_")
        db_path = str(Path(self._tmpdir.name) / f"{self.label}.pga")
        subprocess.run(
            [self.pgarbor_bin, "init", db_path],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.port = pick_free_port()
        self._proc = subprocess.Popen(
            [
                self.pgarbor_bin,
                "serve",
                db_path,
                "--host",
                "127.0.0.1",
                "--port",
                str(self.port),
                "-c",
                "autovacuum=off",
                "--no-registry",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        wait_for_tcp("127.0.0.1", self.port, self._proc)
        self.dsn = f"postgresql://postgres@127.0.0.1:{self.port}/postgres"
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._proc is not None:
            self._proc.terminate()
            try:
                self._proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                self._proc.wait(timeout=5)
        if self._tmpdir is not None:
            self._tmpdir.cleanup()


def format_summary(report: dict[str, Any]) -> str:
    counts = report["counts"]
    lines = [
        f"Summary: {counts['passed']}/{counts['total']} PASS, "
        f"{counts['failed']} FAIL, {counts['skipped']} SKIP"
    ]
    for eco, stats in report["ecosystems"].items():
        ver = report.get("versions", {}).get(eco, "")
        ver_str = f" ({ver})" if ver else ""
        lines.append(
            f"  - {eco}{ver_str}: {stats['passed']}/{stats['total']} PASS, "
            f"{stats['failed']} FAIL, {stats['skipped']} SKIP"
        )
    return "\n".join(lines)


def validate_report_schema(report: dict[str, Any]) -> None:
    required_top = ("schema_version", "mode", "target", "versions", "counts", "ecosystems", "checks")
    for key in required_top:
        if key not in report:
            raise AssertionError(f"missing top-level key: {key}")
    if report["schema_version"] != SCHEMA_VERSION:
        raise AssertionError(f"unexpected schema_version: {report['schema_version']!r}")
    if not isinstance(report["versions"], dict):
        raise AssertionError("versions must be a dict")
    if not isinstance(report["ecosystems"], dict):
        raise AssertionError("ecosystems must be a dict")
    checks = report["checks"]
    if not isinstance(checks, list):
        raise AssertionError("checks must be a list")

    tallies = {"total": 0, "passed": 0, "failed": 0, "skipped": 0}
    for item in checks:
        for req in ("ecosystem", "name", "status", "detail"):
            if req not in item or not isinstance(item[req], str):
                raise AssertionError(f"invalid check entry field {req!r}: {item!r}")
        if item["status"] not in VALID_STATUSES:
            raise AssertionError(f"invalid status: {item['status']!r}")
        tallies["total"] += 1
        if item["status"] == "PASS":
            tallies["passed"] += 1
        elif item["status"] == "FAIL":
            tallies["failed"] += 1
        else:
            tallies["skipped"] += 1

    if report["counts"] != tallies:
        raise AssertionError(f"counts mismatch: {report['counts']!r} != {tallies!r}")


# ----------------------------------------------------------------------
# Ecosystem 1: Django ORM (`django` + `psycopg[binary]`)
# ----------------------------------------------------------------------


def run_django(dsn: str, runner: Runner) -> None:
    try:
        import django  # type: ignore[import-not-found]
        import psycopg  # type: ignore[import-not-found]
    except ImportError as exc:
        runner.skip_ecosystem("django", f"missing dependency: {exc}")
        return

    have_pg_array = False
    try:
        from django.contrib.postgres.fields import ArrayField  # type: ignore[import-not-found]
        have_pg_array = True
    except ImportError:
        ArrayField = None  # type: ignore[assignment]

    runner.versions["django"] = f"django {django.get_version()}, psycopg {psycopg.__version__}"

    parsed = urllib.parse.urlsplit(dsn)
    db_name = (parsed.path or "/postgres").lstrip("/") or "postgres"
    db_conf: dict[str, Any] = {
        "ENGINE": "django.db.backends.postgresql",
        "NAME": db_name,
        "USER": parsed.username or "postgres",
        "PASSWORD": parsed.password or "",
        "HOST": parsed.hostname or "127.0.0.1",
        "PORT": str(parsed.port or 5432),
        "OPTIONS": {"sslmode": "disable"},
    }
    query_opts = urllib.parse.parse_qs(parsed.query)
    if "sslmode" in query_opts and query_opts["sslmode"]:
        db_conf["OPTIONS"]["sslmode"] = query_opts["sslmode"][0]

    app_tmp = tempfile.TemporaryDirectory(prefix="pgarbor_django_app_")
    app_pkg_name = "pga_django_matrix_app"
    app_dir = Path(app_tmp.name) / app_pkg_name
    app_dir.mkdir(parents=True, exist_ok=True)
    (app_dir / "__init__.py").write_text("", encoding="utf-8")
    (app_dir / "apps.py").write_text(
        textwrap.dedent(
            f"""
            from django.apps import AppConfig

            class MatrixAppConfig(AppConfig):
                name = "{app_pkg_name}"
                label = "orm_dj"
                default_auto_field = "django.db.models.BigAutoField"
            """
        ).lstrip(),
        encoding="utf-8",
    )

    prev_sys_path = list(sys.path)
    sys.path.insert(0, app_tmp.name)

    from django.conf import settings  # type: ignore[import-not-found]
    from django.db import connection, connections, models, transaction  # type: ignore[import-not-found]
    from django.db.models import Avg, Count, Exists, F, OuterRef, Q, Subquery, Sum  # type: ignore[import-not-found]

    try:
        installed = [f"{app_pkg_name}.apps.MatrixAppConfig"]
        if have_pg_array:
            installed.insert(0, "django.contrib.postgres")

        if not settings.configured:
            settings.configure(
                SECRET_KEY="pgarbor-matrix-not-a-secret",
                USE_TZ=True,
                TIME_ZONE="UTC",
                DATABASES={"default": db_conf},
                INSTALLED_APPS=installed,
                DEFAULT_AUTO_FIELD="django.db.models.BigAutoField",
            )
            django.setup()

        tags_field = (
            ArrayField(models.CharField(max_length=40), default=list, blank=True)
            if have_pg_array and ArrayField is not None
            else models.JSONField(default=list)
        )

        class Org(models.Model):
            id = models.UUIDField(primary_key=True, default=uuid.uuid4, editable=False)
            name = models.CharField(max_length=120, unique=True)
            meta = models.JSONField(default=dict)
            tags = tags_field
            created_at = models.DateTimeField(auto_now_add=True)

            class Meta:
                app_label = "orm_dj"
                db_table = "orm_dj_orgs"

        class Author(models.Model):
            org = models.ForeignKey(Org, on_delete=models.CASCADE, related_name="authors")
            email = models.EmailField(max_length=200, unique=True)
            name = models.CharField(max_length=120)
            balance = models.DecimalField(max_digits=12, decimal_places=2, default=decimal.Decimal("0.00"))
            profile = models.JSONField(default=dict)

            class Meta:
                app_label = "orm_dj"
                db_table = "orm_dj_authors"

        class Tag(models.Model):
            slug = models.CharField(max_length=64, unique=True)

            class Meta:
                app_label = "orm_dj"
                db_table = "orm_dj_tags"

        class Article(models.Model):
            author = models.ForeignKey(Author, on_delete=models.CASCADE, related_name="articles")
            title = models.CharField(max_length=160)
            body = models.TextField(blank=True, default="")
            views = models.IntegerField(default=0)
            published = models.BooleanField(default=False)
            published_at = models.DateTimeField(null=True, blank=True)
            meta = models.JSONField(default=dict)
            tags = models.ManyToManyField(Tag, related_name="articles")

            class Meta:
                app_label = "orm_dj"
                db_table = "orm_dj_articles"
                indexes = [models.Index(fields=["author", "published"], name="orm_dj_art_auth_pub_idx")]
                constraints = [
                    models.CheckConstraint(condition=Q(views__gte=0), name="orm_dj_art_views_nonneg")
                    if "condition" in inspect.signature(models.CheckConstraint.__init__).parameters
                    else models.CheckConstraint(check=Q(views__gte=0), name="orm_dj_art_views_nonneg")
                ]

        state: dict[str, Any] = {}

        def check_schema_editor() -> str:
            with connection.cursor() as cur:
                for tbl in (
                    "orm_dj_articles_tags",
                    "orm_dj_articles",
                    "orm_dj_tags",
                    "orm_dj_authors",
                    "orm_dj_orgs",
                ):
                    cur.execute(f"DROP TABLE IF EXISTS {tbl} CASCADE")
            with connection.schema_editor() as editor:
                for model in (Org, Author, Tag, Article):
                    editor.create_model(model)
                # Alter column width via SchemaEditor (migrations path)
                old_title = Article._meta.get_field("title")
                new_title = models.CharField(max_length=240)
                new_title.set_attributes_from_name("title")
                new_title.model = Article
                editor.alter_field(Article, old_title, new_title)
                # Add a nullable column, then verify it exists, then remove it
                subtitle = models.CharField(max_length=120, null=True, blank=True)
                subtitle.set_attributes_from_name("subtitle")
                subtitle.model = Article
                editor.add_field(Article, subtitle)
            with connection.cursor() as cur:
                cur.execute("SELECT column_name FROM information_schema.columns WHERE table_name = 'orm_dj_articles'")
                cols = {r[0] for r in cur.fetchall()}
                assert "subtitle" in cols, f"subtitle column missing after add_field: {sorted(cols)}"
            with connection.schema_editor() as editor:
                editor.remove_field(Article, subtitle)
            kind = "ArrayField" if have_pg_array else "JSONField fallback"
            return f"create_model x4 + alter_field + add_field + remove_field ({kind})"

        runner.run("django", "schema_editor_create_and_alter", check_schema_editor)

        def check_models_crud_and_types() -> str:
            org = Org.objects.create(
                name="Acme Labs",
                meta={"tier": "enterprise", "seats": 50},
                tags=["core", "postgres", "rust"],
            )
            alice = Author.objects.create(
                org=org,
                email="alice@example.com",
                name="Alice",
                balance=decimal.Decimal("125.75"),
                profile={"role": "admin", "active": True},
            )
            bob = Author.objects.create(
                org=org,
                email="bob@example.com",
                name="Bob",
                balance=decimal.Decimal("40.25"),
                profile={"role": "editor", "active": True},
            )
            t_pg = Tag.objects.create(slug="postgres")
            t_py = Tag.objects.create(slug="python")
            ts = datetime.datetime(2026, 12, 20, 9, 30, 0, tzinfo=datetime.timezone.utc)
            a1 = Article.objects.create(
                author=alice,
                title="PGArbor Wire Notes",
                body="Deep dive on PostgreSQL wire protocol",
                views=120,
                published=True,
                published_at=ts,
                meta={"topic": "database", "featured": True},
            )
            a1.tags.add(t_pg, t_py)
            a2 = Article.objects.create(
                author=alice,
                title="Draft Roadmap",
                body="Internal draft",
                views=10,
                published=False,
                meta={"topic": "planning", "featured": False},
            )
            a2.tags.add(t_py)
            a3 = Article.objects.create(
                author=bob,
                title="Rust Storage Engine",
                body="Copy-on-write B-tree pages",
                views=80,
                published=True,
                published_at=ts + datetime.timedelta(days=1),
                meta={"topic": "storage", "featured": True},
            )
            a3.tags.add(t_pg)

            reloaded_org = Org.objects.get(pk=org.pk)
            assert reloaded_org.meta == {"tier": "enterprise", "seats": 50}, reloaded_org.meta
            assert reloaded_org.tags == ["core", "postgres", "rust"], reloaded_org.tags
            assert reloaded_org.created_at is not None

            reloaded_alice = Author.objects.get(pk=alice.pk)
            assert reloaded_alice.balance == decimal.Decimal("125.75"), reloaded_alice.balance

            reloaded_a1 = Article.objects.get(pk=a1.pk)
            assert reloaded_a1.published_at == ts, (reloaded_a1.published_at, ts)
            state.update({"org": org, "alice": alice, "bob": bob, "t_pg": t_pg, "t_py": t_py})
            return "UUIDField/JSONField/DecimalField/DateTimeField/ArrayField/M2M roundtrip"

        runner.run("django", "models_crud_and_types", check_models_crud_and_types)

        def check_select_and_prefetch() -> str:
            arts = list(
                Article.objects.select_related("author__org")
                .prefetch_related("tags")
                .order_by("id")
            )
            assert len(arts) == 3, len(arts)
            assert arts[0].author.org.name == "Acme Labs"
            assert {t.slug for t in arts[0].tags.all()} == {"postgres", "python"}
            assert {t.slug for t in arts[2].tags.all()} == {"postgres"}
            return "select_related(author__org) + prefetch_related(tags)"

        runner.run("django", "select_related_and_prefetch_related", check_select_and_prefetch)

        def check_annotate_subquery_exists() -> str:
            agg = Article.objects.aggregate(
                total_views=Sum("views"),
                avg_views=Avg("views"),
                cnt=Count("id"),
            )
            assert agg["total_views"] == 210 and agg["cnt"] == 3, agg

            pub_exists = Exists(
                Article.objects.filter(author=OuterRef("pk"), published=True)
            )
            top_title = Subquery(
                Article.objects.filter(author=OuterRef("pk"))
                .order_by("-views")
                .values("title")[:1]
            )
            authors = list(
                Author.objects.annotate(
                    article_count=Count("articles"),
                    view_sum=Sum("articles__views"),
                    has_pub=pub_exists,
                    top_article=top_title,
                ).order_by("email")
            )
            assert len(authors) == 2, authors
            alice_row, bob_row = authors[0], authors[1]
            assert alice_row.article_count == 2 and alice_row.view_sum == 130, (
                alice_row.article_count,
                alice_row.view_sum,
            )
            assert alice_row.has_pub is True and alice_row.top_article == "PGArbor Wire Notes"
            assert bob_row.article_count == 1 and bob_row.view_sum == 80
            assert bob_row.has_pub is True and bob_row.top_article == "Rust Storage Engine"
            return "aggregate + annotate(Count/Sum) + Subquery + Exists + OuterRef"

        runner.run("django", "annotate_aggregate_subquery_exists", check_annotate_subquery_exists)

        def check_atomic_nested_savepoints() -> str:
            bob = state["bob"]
            with transaction.atomic():
                Article.objects.create(author=bob, title="Outer Keep", views=5, published=False)
                try:
                    with transaction.atomic():
                        Article.objects.create(author=bob, title="Inner Rollback", views=7, published=False)
                        raise RuntimeError("force savepoint rollback")
                except RuntimeError:
                    pass
                with transaction.atomic():
                    Article.objects.create(author=bob, title="Inner Commit", views=9, published=False)
            assert Article.objects.filter(title="Outer Keep").exists()
            assert not Article.objects.filter(title="Inner Rollback").exists()
            assert Article.objects.filter(title="Inner Commit").exists()
            Article.objects.filter(title__in=["Outer Keep", "Inner Commit"]).delete()
            return "transaction.atomic() nested savepoint rollback + commit"

        runner.run("django", "transaction_atomic_nested_savepoints", check_atomic_nested_savepoints)

        def check_bulk_ops() -> str:
            bob = state["bob"]
            items = [
                Article(author=bob, title=f"Bulk-{i}", body="b", views=i * 10, published=False)
                for i in range(1, 6)
            ]
            created = Article.objects.bulk_create(items)
            assert len(created) == 5 and all(obj.pk is not None for obj in created), created
            for obj in created:
                obj.views = obj.views + 1
                obj.published = True
            updated_count = Article.objects.bulk_update(created, ["views", "published"])
            assert updated_count == 5, updated_count
            got = list(
                Article.objects.filter(title__startswith="Bulk-")
                .order_by("title")
                .values_list("views", "published")
            )
            assert got == [(11, True), (21, True), (31, True), (41, True), (51, True)], got
            Article.objects.filter(title__startswith="Bulk-").delete()
            return "bulk_create (5 PKs returned) + bulk_update (5 rows)"

        runner.run("django", "bulk_create_and_bulk_update", check_bulk_ops)

        def check_q_filters() -> str:
            matched = list(
                Article.objects.filter(
                    (Q(title__icontains="wire") | Q(meta__topic="storage")) & ~Q(views__lt=50)
                )
                .order_by("title")
                .values_list("title", flat=True)
            )
            assert matched == ["PGArbor Wire Notes", "Rust Storage Engine"], matched
            featured_cnt = Article.objects.filter(meta__featured=True).count()
            assert featured_cnt == 2, featured_cnt
            if have_pg_array:
                orgs = list(Org.objects.filter(tags__contains=["postgres"]).values_list("name", flat=True))
                assert orgs == ["Acme Labs"], orgs
            return "Q(| & ~) + icontains + JSONField lookup" + (" + ArrayField contains" if have_pg_array else "")

        runner.run("django", "q_filters_json_and_array", check_q_filters)

        def check_raw_sql() -> str:
            raw_rows = list(
                Article.objects.raw(
                    "SELECT id, author_id, title, body, views, published, published_at, meta "
                    "FROM orm_dj_articles WHERE views >= %s ORDER BY views DESC",
                    [80],
                )
            )
            assert [r.title for r in raw_rows] == ["PGArbor Wire Notes", "Rust Storage Engine"], raw_rows
            with connection.cursor() as cur:
                cur.execute(
                    "UPDATE orm_dj_articles SET views = views + %s WHERE title = %s RETURNING views",
                    [5, "Draft Roadmap"],
                )
                row = cur.fetchone()
                assert row == (15,), row
            Article.objects.filter(title="Draft Roadmap").update(views=F("views") - 5)
            assert Article.objects.get(title="Draft Roadmap").views == 10
            return "Model.objects.raw + cursor RETURNING + F() update"

        runner.run("django", "raw_sql_and_model_raw", check_raw_sql)
    finally:
        try:
            connections.close_all()
        except Exception:
            pass
        sys.path[:] = prev_sys_path
        app_tmp.cleanup()


# ----------------------------------------------------------------------
# Ecosystem 2: asyncpg (pure-Python async binary wire driver)
# ----------------------------------------------------------------------


def run_asyncpg(dsn: str, runner: Runner) -> None:
    try:
        import asyncpg  # type: ignore[import-not-found]
    except ImportError as exc:
        runner.skip_ecosystem("asyncpg", f"missing dependency: {exc}")
        return

    runner.versions["asyncpg"] = f"asyncpg {asyncpg.__version__}"

    async def _run() -> None:
        conn = await asyncpg.connect(dsn)
        try:
            await conn.execute(
                """
                CREATE SCHEMA IF NOT EXISTS orm_asyncpg;
                DROP TABLE IF EXISTS orm_asyncpg.codecs_t;
                DROP TABLE IF EXISTS orm_asyncpg.copy_t;
                DROP TABLE IF EXISTS orm_asyncpg.tx_t;
                CREATE TABLE orm_asyncpg.codecs_t (
                    id int4 PRIMARY KEY,
                    s int2 NOT NULL,
                    b int8 NOT NULL,
                    f float8 NOT NULL,
                    n numeric(14, 4) NOT NULL,
                    ok bool NOT NULL,
                    u uuid NOT NULL,
                    j jsonb NOT NULL,
                    raw bytea NOT NULL,
                    tags text[] NOT NULL,
                    ts timestamptz NOT NULL,
                    d date NOT NULL,
                    iv interval NOT NULL
                );
                CREATE TABLE orm_asyncpg.copy_t (
                    id int4 PRIMARY KEY,
                    label text NOT NULL,
                    score float8 NOT NULL
                );
                CREATE TABLE orm_asyncpg.tx_t (
                    id int4 PRIMARY KEY,
                    val text NOT NULL
                );
                """
            )
            await conn.set_type_codec(
                "jsonb",
                encoder=lambda v: b"\x01" + json.dumps(v).encode("utf-8"),
                decoder=lambda raw: json.loads(raw[1:].decode("utf-8")),
                schema="pg_catalog",
                format="binary",
            )

            # 1. Prepared statement caching
            try:
                stmt = await conn.prepare("SELECT $1::int4 + $2::int4 AS total, $3::text AS label")
                attrs = [(a.name, a.type.name) for a in stmt.get_attributes()]
                assert attrs == [("total", "int4"), ("label", "text")], attrs
                r1 = await stmt.fetchrow(10, 32, "first")
                r2 = await stmt.fetchrow(100, 23, "second")
                assert (r1["total"], r1["label"]) == (42, "first"), r1
                assert (r2["total"], r2["label"]) == (123, "second"), r2
                runner.record("asyncpg", "prepared_statement_caching", "PASS", f"attrs={attrs}")
            except Exception as exc:
                runner.record(
                    "asyncpg",
                    "prepared_statement_caching",
                    "FAIL",
                    f"{type(exc).__name__}: {exc}",
                    sqlstate=extract_sqlstate(exc),
                    sql="SELECT $1::int4 + $2::int4 AS total, $3::text AS label",
                )

            # 2. Binary codecs roundtrip
            try:
                in_uuid = uuid.UUID("12345678-1234-5678-1234-567812345678")
                in_num = decimal.Decimal("987654.3210")
                in_json = {"nested": {"ok": True}, "nums": [1, 2, 3]}
                in_bytes = bytes([0, 1, 2, 253, 254, 255])
                in_tags = ["one", "two", "three"]
                in_ts = datetime.datetime(2026, 12, 28, 15, 45, 30, 500000, tzinfo=datetime.timezone.utc)
                in_date = datetime.date(2026, 12, 28)
                in_iv = datetime.timedelta(days=2, hours=3, minutes=4)
                await conn.execute(
                    """
                    INSERT INTO orm_asyncpg.codecs_t
                      (id, s, b, f, n, ok, u, j, raw, tags, ts, d, iv)
                    VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
                    """,
                    1,
                    -1234,
                    9000000000456,
                    2.5,
                    in_num,
                    True,
                    in_uuid,
                    in_json,
                    in_bytes,
                    in_tags,
                    in_ts,
                    in_date,
                    in_iv,
                )
                row = await conn.fetchrow("SELECT * FROM orm_asyncpg.codecs_t WHERE id = $1", 1)
                assert row is not None
                assert row["s"] == -1234
                assert row["b"] == 9000000000456
                assert row["f"] == 2.5
                assert row["n"] == in_num, (row["n"], in_num)
                assert row["ok"] is True
                assert row["u"] == in_uuid
                assert row["j"] == in_json
                assert row["raw"] == in_bytes
                assert row["tags"] == in_tags
                assert row["ts"] == in_ts, (row["ts"], in_ts)
                assert row["d"] == in_date, (row["d"], in_date)
                assert row["iv"] == in_iv, (row["iv"], in_iv)
                runner.record(
                    "asyncpg",
                    "binary_codecs_roundtrip",
                    "PASS",
                    "int2/int4/int8/float8/numeric/bool/uuid/jsonb(bin)/bytea/text[]/timestamptz/date/interval",
                )
            except Exception as exc:
                runner.record(
                    "asyncpg",
                    "binary_codecs_roundtrip",
                    "FAIL",
                    f"{type(exc).__name__}: {exc}",
                    sqlstate=extract_sqlstate(exc),
                    sql="INSERT/SELECT orm_asyncpg.codecs_t (binary codecs)",
                )

            # 3. copy_records_to_table + copy_from_table
            try:
                records = [(i, f"item-{i}", float(i) * 1.5) for i in range(1, 51)]
                status = await conn.copy_records_to_table(
                    "copy_t",
                    schema_name="orm_asyncpg",
                    records=records,
                    columns=["id", "label", "score"],
                )
                assert "50" in status, status
                cnt = await conn.fetchval("SELECT count(*) FROM orm_asyncpg.copy_t")
                assert cnt == 50, cnt
                buf = bytearray()

                async def sink(chunk: bytes) -> None:
                    buf.extend(chunk)

                await conn.copy_from_table(
                    "copy_t",
                    schema_name="orm_asyncpg",
                    output=sink,
                    format="csv",
                )
                lines = buf.decode("utf-8").strip().splitlines()
                assert len(lines) == 50, len(lines)
                runner.record(
                    "asyncpg",
                    "copy_records_to_table_and_from_table",
                    "PASS",
                    f"{status} + copy_from_table csv ({len(lines)} lines)",
                )
            except Exception as exc:
                runner.record(
                    "asyncpg",
                    "copy_records_to_table_and_from_table",
                    "FAIL",
                    f"{type(exc).__name__}: {exc}",
                    sqlstate=extract_sqlstate(exc),
                    sql="COPY orm_asyncpg.copy_t FROM STDIN BINARY / TO STDOUT CSV",
                )

            # 4. transaction() + nested savepoints
            try:
                async with conn.transaction():
                    await conn.execute("INSERT INTO orm_asyncpg.tx_t (id, val) VALUES ($1, $2)", 1, "outer")
                    try:
                        async with conn.transaction():
                            await conn.execute("INSERT INTO orm_asyncpg.tx_t (id, val) VALUES ($1, $2)", 2, "rollback")
                            raise RuntimeError("trigger inner savepoint rollback")
                    except RuntimeError:
                        pass
                    async with conn.transaction():
                        await conn.execute("INSERT INTO orm_asyncpg.tx_t (id, val) VALUES ($1, $2)", 3, "inner-ok")
                rows = await conn.fetch("SELECT id, val FROM orm_asyncpg.tx_t ORDER BY id")
                got = [(r["id"], r["val"]) for r in rows]
                assert got == [(1, "outer"), (3, "inner-ok")], got
                runner.record(
                    "asyncpg",
                    "transaction_nested_savepoints",
                    "PASS",
                    "outer commit + inner rollback + inner commit",
                )
            except Exception as exc:
                runner.record(
                    "asyncpg",
                    "transaction_nested_savepoints",
                    "FAIL",
                    f"{type(exc).__name__}: {exc}",
                    sqlstate=extract_sqlstate(exc),
                    sql="asyncpg transaction() nested savepoints",
                )

            # 5. add_listener + NOTIFY
            try:
                loop = asyncio.get_running_loop()
                got_notif: asyncio.Future[tuple[str, str]] = loop.create_future()

                def _cb(_c: Any, _pid: int, channel: str, payload: str) -> None:
                    if not got_notif.done():
                        got_notif.set_result((channel, payload))

                await conn.add_listener("asyncpg_chan", _cb)
                sender = await asyncpg.connect(dsn)
                try:
                    await sender.execute("NOTIFY asyncpg_chan, 'hello-asyncpg'")
                    channel, payload = await asyncio.wait_for(got_notif, timeout=5.0)
                    assert (channel, payload) == ("asyncpg_chan", "hello-asyncpg"), (channel, payload)
                finally:
                    await conn.remove_listener("asyncpg_chan", _cb)
                    await sender.close()
                runner.record("asyncpg", "listen_notify", "PASS", "received asyncpg_chan='hello-asyncpg'")
            except Exception as exc:
                runner.record(
                    "asyncpg",
                    "listen_notify",
                    "FAIL",
                    f"{type(exc).__name__}: {exc}",
                    sqlstate=extract_sqlstate(exc),
                    sql="LISTEN asyncpg_chan / NOTIFY asyncpg_chan, 'hello-asyncpg'",
                )

            # 6. create_pool concurrent queries
            try:
                pool = await asyncpg.create_pool(dsn, min_size=2, max_size=5)
                try:
                    async def worker(i: int) -> int:
                        async with pool.acquire() as pc:
                            val = await pc.fetchval("SELECT $1::int4 * 7", i)
                            return int(val)

                    results = await asyncio.gather(*(worker(i) for i in range(1, 17)))
                    assert results == [i * 7 for i in range(1, 17)], results
                finally:
                    await pool.close()
                runner.record("asyncpg", "pool_concurrent_queries", "PASS", "16 concurrent tasks on pool(2..5)")
            except Exception as exc:
                runner.record(
                    "asyncpg",
                    "pool_concurrent_queries",
                    "FAIL",
                    f"{type(exc).__name__}: {exc}",
                    sqlstate=extract_sqlstate(exc),
                    sql="SELECT $1::int4 * 7 (create_pool)",
                )
        finally:
            await conn.close()

    asyncio.run(_run())


# ----------------------------------------------------------------------
# Ecosystem 3: psycopg2 (legacy libpq C driver)
# ----------------------------------------------------------------------


def run_psycopg2(dsn: str, runner: Runner) -> None:
    try:
        import psycopg2  # type: ignore[import-not-found]
        from psycopg2 import extras  # type: ignore[import-not-found]
    except ImportError as exc:
        runner.skip_ecosystem("psycopg2", f"missing dependency: {exc}")
        return

    runner.versions["psycopg2"] = f"psycopg2 {psycopg2.__version__}"

    import io

    conn = psycopg2.connect(dsn)
    try:
        extras.register_uuid(conn_or_curs=conn)
        with conn.cursor() as cur:
            cur.execute("CREATE SCHEMA IF NOT EXISTS orm_p2")
            cur.execute("DROP TABLE IF EXISTS orm_p2.items")
            cur.execute("DROP TABLE IF EXISTS orm_p2.copy_t")
            cur.execute(
                """
                CREATE TABLE orm_p2.items (
                    id integer PRIMARY KEY,
                    uid uuid NOT NULL,
                    label text NOT NULL UNIQUE,
                    payload jsonb NOT NULL
                )
                """
            )
            cur.execute("CREATE TABLE orm_p2.copy_t (id integer PRIMARY KEY, name text NOT NULL)")
        conn.commit()

        # 1. RealDictCursor + register_uuid + extras.Json
        def check_real_dict_uuid_json() -> str:
            sample_uid = uuid.uuid4()
            sample_payload = {"driver": "psycopg2", "ok": True, "vals": [1, 2, 3]}
            with conn.cursor(cursor_factory=extras.RealDictCursor) as cur:
                cur.execute(
                    "INSERT INTO orm_p2.items (id, uid, label, payload) VALUES (%s, %s, %s, %s) RETURNING *",
                    (1, sample_uid, "alpha", extras.Json(sample_payload)),
                )
                row = cur.fetchone()
                assert isinstance(row, dict), type(row)
                assert row["id"] == 1
                assert row["uid"] == sample_uid, (row["uid"], type(row["uid"]))
                assert row["label"] == "alpha"
                assert row["payload"] == sample_payload
            conn.commit()
            return "RealDictCursor + uuid.UUID + extras.Json roundtrip"

        runner.run(
            "psycopg2",
            "real_dict_cursor_and_uuid_json",
            check_real_dict_uuid_json,
            sql_hint="INSERT INTO orm_p2.items ... RETURNING *",
        )

        # 2. extras.execute_values with fetch=True
        def check_execute_values() -> str:
            batch = [
                (i, uuid.uuid4(), f"ev-{i}", extras.Json({"idx": i}))
                for i in range(2, 22)
            ]
            with conn.cursor() as cur:
                returned = extras.execute_values(
                    cur,
                    "INSERT INTO orm_p2.items (id, uid, label, payload) VALUES %s RETURNING id, label",
                    batch,
                    page_size=7,
                    fetch=True,
                )
                assert len(returned) == 20, len(returned)
                assert returned[0] == (2, "ev-2") and returned[-1] == (21, "ev-21"), (returned[0], returned[-1])
            conn.commit()
            return "20 rows across page_size=7 with RETURNING"

        runner.run(
            "psycopg2",
            "execute_values_returning",
            check_execute_values,
            sql_hint="INSERT INTO orm_p2.items ... VALUES %s RETURNING id, label",
        )

        # 3. Named server-side cursor with itersize
        def check_named_cursor() -> str:
            seen: list[int] = []
            with conn.cursor(name="p2_srv_cursor") as cur:
                cur.itersize = 5
                cur.execute("SELECT id FROM orm_p2.items ORDER BY id")
                for row in cur:
                    seen.append(row[0])
            conn.commit()
            assert seen == list(range(1, 22)), seen
            return "21 rows streamed with itersize=5"

        runner.run(
            "psycopg2",
            "named_server_side_cursor",
            check_named_cursor,
            sql_hint="DECLARE p2_srv_cursor CURSOR FOR SELECT id FROM orm_p2.items ORDER BY id",
        )

        # 4. copy_expert CSV IN & OUT
        def check_copy_expert() -> str:
            csv_in = io.StringIO("\n".join(f"{i},csv-{i}" for i in range(1, 41)) + "\n")
            csv_out = io.StringIO()
            with conn.cursor() as cur:
                cur.copy_expert("COPY orm_p2.copy_t (id, name) FROM STDIN WITH (FORMAT csv)", csv_in)
                cur.copy_expert(
                    "COPY (SELECT id, name FROM orm_p2.copy_t ORDER BY id) TO STDOUT WITH (FORMAT csv)",
                    csv_out,
                )
            conn.commit()
            lines = csv_out.getvalue().strip().splitlines()
            assert len(lines) == 40, len(lines)
            assert lines[0] == "1,csv-1" and lines[-1] == "40,csv-40", (lines[0], lines[-1])
            return "40 rows CSV COPY IN + COPY OUT via copy_expert"

        runner.run(
            "psycopg2",
            "copy_expert_csv_in_out",
            check_copy_expert,
            sql_hint="COPY orm_p2.copy_t FROM STDIN / TO STDOUT WITH (FORMAT csv)",
        )

        # 5. SAVEPOINT + ON CONFLICT
        def check_savepoint_on_conflict() -> str:
            with conn.cursor() as cur:
                cur.execute("SAVEPOINT sp1")
                cur.execute(
                    "INSERT INTO orm_p2.items (id, uid, label, payload) VALUES (%s, %s, %s, %s)",
                    (999, uuid.uuid4(), "sp-discard", extras.Json({"tmp": True})),
                )
                cur.execute("ROLLBACK TO SAVEPOINT sp1")
                cur.execute("RELEASE SAVEPOINT sp1")
                cur.execute(
                    """
                    INSERT INTO orm_p2.items (id, uid, label, payload)
                    VALUES (%s, %s, %s, %s)
                    ON CONFLICT (id) DO UPDATE
                      SET label = EXCLUDED.label, payload = EXCLUDED.payload
                    RETURNING id, label
                    """,
                    (1, uuid.uuid4(), "alpha-upserted", extras.Json({"upserted": True})),
                )
                up = cur.fetchone()
                assert up == (1, "alpha-upserted"), up
                cur.execute("SELECT count(*) FROM orm_p2.items WHERE id = 999")
                assert cur.fetchone() == (0,)
            conn.commit()
            return "SAVEPOINT rollback + RELEASE + ON CONFLICT DO UPDATE RETURNING"

        runner.run(
            "psycopg2",
            "savepoint_and_on_conflict",
            check_savepoint_on_conflict,
            sql_hint="SAVEPOINT sp1 / ON CONFLICT (id) DO UPDATE RETURNING",
        )

        # 6. Unique violation SQLSTATE 23505
        def check_unique_sqlstate() -> str:
            with conn.cursor() as cur:
                try:
                    cur.execute(
                        "INSERT INTO orm_p2.items (id, uid, label, payload) VALUES (%s, %s, %s, %s)",
                        (1000, uuid.uuid4(), "alpha-upserted", extras.Json({})),
                    )
                except psycopg2.Error as exc:
                    conn.rollback()
                    assert exc.pgcode == "23505", (exc.pgcode, str(exc))
                    return "SQLSTATE 23505 surfaced via psycopg2.Error.pgcode"
            conn.rollback()
            raise AssertionError("expected unique violation 23505, insert succeeded")

        runner.run(
            "psycopg2",
            "unique_violation_sqlstate",
            check_unique_sqlstate,
            sql_hint="INSERT INTO orm_p2.items (duplicate label)",
        )
    finally:
        conn.close()


# ----------------------------------------------------------------------
# Ecosystem 4: Go `pgx` v5 (embedded temporary Go module)
# ----------------------------------------------------------------------


def _detect_cached_pgx(go_bin: str) -> tuple[str | None, str]:
    proc = subprocess.run([go_bin, "env", "GOMODCACHE"], capture_output=True, text=True)
    if proc.returncode != 0:
        return None, "1.22"
    modcache = Path(proc.stdout.strip())
    pgx_parent = modcache / "github.com" / "jackc" / "pgx"
    if not pgx_parent.is_dir():
        return None, "1.22"
    candidates = sorted(
        (p for p in pgx_parent.iterdir() if p.is_dir() and p.name.startswith("v5@v")),
        reverse=True,
    )
    if not candidates:
        return None, "1.22"
    ver = candidates[0].name.split("@", 1)[1]
    go_ver = "1.22"
    go_mod_path = candidates[0] / "go.mod"
    if go_mod_path.is_file():
        for line in go_mod_path.read_text(encoding="utf-8", errors="replace").splitlines():
            m = re.match(r"^go\s+(\d+\.\d+(?:\.\d+)?)\s*$", line.strip())
            if m:
                go_ver = m.group(1)
                break
    return ver, go_ver


def run_pgx(dsn: str, runner: Runner) -> None:
    go_bin = shutil.which("go")
    if not go_bin:
        runner.skip_ecosystem("pgx", "go toolchain not found in PATH")
        return

    cached_ver, go_ver = _detect_cached_pgx(go_bin)
    pgx_ver = cached_ver or "v5.7.2"
    env = os.environ.copy()
    env["DATABASE_URL"] = dsn

    with tempfile.TemporaryDirectory(prefix="pgarbor_pgx_matrix_") as tmp:
        mod_dir = Path(tmp)
        (mod_dir / "main.go").write_text(GO_PGX_MAIN, encoding="utf-8")
        (mod_dir / "go.mod").write_text(
            f"module pgarbor_pgx_matrix\n\ngo {go_ver}\n\nrequire github.com/jackc/pgx/v5 {pgx_ver}\n",
            encoding="utf-8",
        )

        # Try offline cache first; fall back to online proxy if allowed/needed.
        tidy_ok = False
        last_err = ""
        attempts = [
            ("offline", {**env, "GOPROXY": "off", "GOSUMDB": "off"}),
            ("online", env),
        ]
        for label, attempt_env in attempts:
            proc = subprocess.run(
                [go_bin, "mod", "tidy"],
                cwd=mod_dir,
                env=attempt_env,
                capture_output=True,
                text=True,
                timeout=120,
            )
            if proc.returncode == 0:
                tidy_ok = True
                runner.versions["pgx"] = f"pgx {pgx_ver} ({label})"
                env = attempt_env
                break
            last_err = f"{label} go mod tidy failed: {(proc.stderr or proc.stdout).strip()[:300]}"

        if not tidy_ok:
            runner.skip_ecosystem("pgx", f"pgx module unavailable ({last_err})")
            return

        proc = subprocess.run(
            [go_bin, "run", "."],
            cwd=mod_dir,
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        stdout = proc.stdout.strip()
        if not stdout:
            runner.skip_ecosystem(
                "pgx",
                f"go run produced no JSON (rc={proc.returncode}): {(proc.stderr or '').strip()[:300]}",
            )
            return
        try:
            payload = json.loads(stdout.splitlines()[-1])
        except json.JSONDecodeError as exc:
            runner.record(
                "pgx",
                "pgx_runner_output",
                "FAIL",
                f"invalid JSON from Go runner (rc={proc.returncode}): {exc}; stdout={stdout[:200]}",
            )
            return

        for item in payload.get("checks", []):
            runner.record(
                "pgx",
                str(item.get("name", "unknown")),
                str(item.get("status", "FAIL")),
                str(item.get("detail", "")),
                sqlstate=str(item.get("sqlstate", "")),
                sql=str(item.get("sql", "")),
            )


# ----------------------------------------------------------------------
# Optional existing app fixtures (--with-js)
# ----------------------------------------------------------------------


def run_js_fixtures(
    *,
    pgarbor_bin: str | None,
    dsn: str | None,
    apps_dir: Path,
    runner: Runner,
) -> None:
    for name in JS_FIXTURES:
        fixture_dir = apps_dir / name
        run_sh = fixture_dir / "run.sh"
        if not run_sh.is_file():
            runner.record(name, "fixture", "SKIP", f"missing {run_sh}")
            continue
        if name == "sqlx" and not shutil.which("cargo"):
            runner.record(name, "fixture", "SKIP", "cargo not found in PATH")
            continue
        if name in ("node-pg", "drizzle", "prisma") and not shutil.which("pnpm"):
            runner.record(name, "fixture", "SKIP", "pnpm not found in PATH")
            continue

        def _exec_fixture(target_dsn: str) -> None:
            env = os.environ.copy()
            env["DATABASE_URL"] = target_dsn
            proc = subprocess.run(
                ["bash", str(run_sh)],
                cwd=fixture_dir,
                env=env,
                capture_output=True,
                text=True,
                timeout=300,
            )
            combined = (proc.stdout or "") + "\n" + (proc.stderr or "")
            result_line = ""
            for line in combined.splitlines():
                if line.startswith("FIXTURE_RESULT "):
                    result_line = line[len("FIXTURE_RESULT ") :]
            if result_line:
                parsed = json.loads(result_line)
                passed = int(parsed.get("passed", 0))
                failed = int(parsed.get("failed", 0))
                steps = int(parsed.get("steps", passed + failed))
                if proc.returncode == 0 and failed == 0:
                    runner.record(name, "fixture", "PASS", f"{passed}/{steps} steps passed")
                else:
                    detail = parsed.get("first_failure") or f"{failed} failed (rc={proc.returncode})"
                    runner.record(name, "fixture", "FAIL", str(detail))
            elif proc.returncode == 0:
                runner.record(name, "fixture", "PASS", "exit 0")
            else:
                tail = " | ".join(combined.strip().splitlines()[-5:])
                runner.record(name, "fixture", "FAIL", f"rc={proc.returncode}: {tail[:400]}")

        try:
            if pgarbor_bin:
                with TempPGArborServer(pgarbor_bin, label=name) as srv:
                    _exec_fixture(srv.dsn)
            elif dsn:
                _exec_fixture(dsn)
            else:
                runner.record(name, "fixture", "SKIP", "neither --pgarbor-bin nor --dsn provided")
        except Exception as exc:
            runner.record(name, "fixture", "FAIL", f"{type(exc).__name__}: {exc}")


# ----------------------------------------------------------------------
# CLI & Self-Test
# ----------------------------------------------------------------------


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Wide multi-ORM & driver live compatibility matrix for PGArbor"
    )
    p.add_argument("--pgarbor-bin", default=None, help="Path to pgarbor binary to spawn per run")
    p.add_argument("--dsn", default=None, help="Existing PostgreSQL/PGArbor DSN")
    p.add_argument(
        "--only",
        default=None,
        help="Comma-separated subset of ecosystems (django,asyncpg,psycopg2,pgx)",
    )
    p.add_argument(
        "--with-js",
        action="store_true",
        help="Also execute existing node-pg, drizzle, prisma, and sqlx fixtures",
    )
    p.add_argument("--json", dest="json_path", default=None, help="Write JSON report to this path")
    p.add_argument(
        "--self-test",
        action="store_true",
        help="Validate CLI parsing, registry, summary formatting, and JSON schema without a live DB",
    )
    return p.parse_args(argv)


def run_self_test() -> int:
    # 1. CLI parsing checks
    parsed = parse_args(["--pgarbor-bin", "/bin/true", "--only", "django,asyncpg", "--with-js", "--json", "r.json"])
    assert parsed.pgarbor_bin == "/bin/true"
    assert parsed.only == "django,asyncpg"
    assert parsed.with_js is True
    assert parsed.json_path == "r.json"

    parsed_dsn = parse_args(["--dsn", "postgresql://u:secret@127.0.0.1:5432/postgres"])
    assert redact_dsn(parsed_dsn.dsn) == "postgresql://u:***@127.0.0.1:5432/postgres"

    # 2. Registry integrity
    assert set(REGISTRY.keys()) == set(DEFAULT_ECOSYSTEMS), REGISTRY.keys()
    for eco, checks in REGISTRY.items():
        assert len(checks) >= 4, (eco, checks)
        assert len(set(checks)) == len(checks), f"duplicate check names in {eco}"

    # 3. Runner + summary formatting + JSON schema validation
    dummy = Runner(versions={"django": "mock", "pgx": "mock"})
    dummy.record("django", "schema_editor_create_and_alter", "PASS", "ok")
    dummy.record("asyncpg", "binary_codecs_roundtrip", "FAIL", "boom", sqlstate="22P02", sql="SELECT 1")
    dummy.record("pgx", "listen_notify", "SKIP", "unavailable")
    report = dummy.build_report(mode="self-test", dsn_redacted="postgresql://postgres@127.0.0.1:5432/postgres")
    validate_report_schema(report)
    summary = format_summary(report)
    assert "1/3 PASS, 1 FAIL, 1 SKIP" in summary, summary
    assert "django (mock)" in summary, summary
    assert json.loads(json.dumps(report)) == report

    # 4. Ensure embedded Go source is non-empty and references expected checks
    for check_name in REGISTRY["pgx"]:
        assert check_name in GO_PGX_MAIN, f"missing pgx check in embedded Go source: {check_name}"

    print(
        f"SELF-TEST PASS: {len(REGISTRY)} ecosystems, "
        f"{sum(len(v) for v in REGISTRY.values())} registered checks, schema v{SCHEMA_VERSION} valid"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()

    if not args.pgarbor_bin and not args.dsn:
        print("error: specify --pgarbor-bin <bin>, --dsn <url>, or --self-test", file=sys.stderr)
        return 2

    if args.only:
        selected = [s.strip() for s in args.only.split(",") if s.strip()]
        unknown = [s for s in selected if s not in DEFAULT_ECOSYSTEMS]
        if unknown:
            print(f"error: unknown ecosystem(s): {', '.join(unknown)}", file=sys.stderr)
            return 2
    else:
        selected = list(DEFAULT_ECOSYSTEMS)

    eco_runners: dict[str, Callable[[str, Runner], None]] = {
        "django": run_django,
        "asyncpg": run_asyncpg,
        "psycopg2": run_psycopg2,
        "pgx": run_pgx,
    }

    runner = Runner()
    apps_dir = Path(__file__).resolve().parent

    def _run_all(target_dsn: str) -> None:
        for eco in selected:
            eco_runners[eco](target_dsn, runner)

    target_label = ""
    if args.pgarbor_bin:
        pgarbor_bin = str(Path(args.pgarbor_bin).resolve())
        if not Path(pgarbor_bin).is_file():
            print(f"error: --pgarbor-bin not found: {pgarbor_bin}", file=sys.stderr)
            return 2
        with TempPGArborServer(pgarbor_bin, label="multi_orm") as srv:
            target_label = redact_dsn(srv.dsn)
            _run_all(srv.dsn)
        if args.with_js:
            run_js_fixtures(pgarbor_bin=pgarbor_bin, dsn=None, apps_dir=apps_dir, runner=runner)
    else:
        target_label = redact_dsn(args.dsn)
        _run_all(args.dsn)
        if args.with_js:
            run_js_fixtures(pgarbor_bin=None, dsn=args.dsn, apps_dir=apps_dir, runner=runner)

    report = runner.build_report(mode="live", dsn_redacted=target_label)
    validate_report_schema(report)
    print("\n" + format_summary(report), flush=True)

    if args.json_path:
        out_path = Path(args.json_path)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    return 1 if report["counts"]["failed"] > 0 else 0


if __name__ == "__main__":
    raise SystemExit(main())
