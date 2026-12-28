#!/usr/bin/env python3
"""Real-world Supabase, PostgREST, driver & bidirectional pg_dump drop-in torture suite (#189).

Compares a live PGArbor server directly against a live PostgreSQL 18.7 oracle across:
  1. PostgREST schema-cache introspection queries (`pg_class`, `pg_attribute`, `pg_constraint`,
     `pg_proc`, `pg_namespace`, `pg_description`, `pg_type`, `pg_enum`, `pg_views`, `pg_matviews`,
     `pg_roles`) — verifying identical column shapes and matching rows for the test schema.
  2. Supabase Auth / Storage / Realtime simulation: `auth`, `storage`, `extensions` schemas,
     `auth.uid()` / `auth.jwt()` reading `current_setting('request.jwt.claims', true)::jsonb`,
     `SET LOCAL ROLE anon / authenticated / service_role`, RLS `USING` + `WITH CHECK` policies,
     `pgcrypto` (`gen_salt`, `crypt`, `digest`, `hmac`), `uuid-ossp`, `pg_trgm`,
     `pg_stat_statements`, JSONB ops, `updated_at` trigger, and `LISTEN`/`NOTIFY`.
  3. Driver torture checks: `psycopg` v3 binary wire protocol (`binary=True`) across scalar,
     temporal, JSONB, UUID, bytea, numeric, and array types; prepared & unnamed statement reuse
     (PgBouncer transaction-mode pattern); and bidirectional `pg_dump` <-> `psql` / `pg_restore`
     roundtrip between PGArbor and PostgreSQL 18.7.

Example:
  uv run --no-project --with 'psycopg[binary]' python3 tests/apps/supabase_dropin_matrix.py \\
    --pgarbor-dsn 'postgresql://postgres@127.0.0.1:54399/postgres' \\
    --oracle-dsn 'postgresql://postgres:postgres@127.0.0.1:54321/postgres'
"""

from __future__ import annotations

import argparse
import datetime
import decimal
import json
import math
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

try:
    import psycopg
except ImportError as exc:  # pragma: no cover
    print(f"error: psycopg (v3) is required (try uv run --with 'psycopg[binary]'): {exc}", file=sys.stderr)
    sys.exit(2)


TEST_SCHEMA = "supa_dropin"
TEST_ROLES = ("supa_anon", "supa_authenticated", "supa_service_role")


@dataclass
class CheckResult:
    name: str
    status: str  # PASS | FAIL | SKIP
    detail: str = ""
    category: str = ""


@dataclass
class Runner:
    results: list[CheckResult] = field(default_factory=list)

    def run(self, category: str, name: str, fn: Callable[[], str | None]) -> None:
        try:
            detail = fn() or ""
            self.results.append(CheckResult(name=name, status="PASS", detail=detail, category=category))
            suffix = f" ({detail})" if detail else ""
            print(f"PASS [{category}] {name}{suffix}", flush=True)
        except SkipCheck as exc:
            self.results.append(CheckResult(name=name, status="SKIP", detail=str(exc), category=category))
            print(f"SKIP [{category}] {name} ({exc})", flush=True)
        except Exception as exc:
            msg = f"{type(exc).__name__}: {exc}"
            self.results.append(CheckResult(name=name, status="FAIL", detail=msg, category=category))
            print(f"FAIL [{category}] {name}: {msg}", flush=True)


class SkipCheck(Exception):
    pass


def normalize_val(v: Any) -> Any:
    if isinstance(v, (bytes, bytearray, memoryview)):
        return bytes(v).hex()
    if isinstance(v, decimal.Decimal):
        return str(v.normalize()) if v != 0 else "0"
    if isinstance(v, datetime.datetime):
        return v.astimezone(datetime.timezone.utc).isoformat()
    if isinstance(v, uuid.UUID):
        return str(v)
    if isinstance(v, list):
        return [normalize_val(x) for x in v]
    if isinstance(v, tuple):
        return tuple(normalize_val(x) for x in v)
    return v


def normalize_rows(rows: list[tuple[Any, ...]]) -> list[tuple[Any, ...]]:
    return [tuple(normalize_val(c) for c in row) for row in rows]


def setup_fixture(conn: psycopg.Connection, *, is_oracle: bool) -> None:
    """Create a realistic Supabase-style schema, roles, extensions, functions, views, matviews, RLS & triggers."""
    with conn.cursor() as cur:
        # Clean previous run idempotently.
        cur.execute(f"DROP SCHEMA IF EXISTS {TEST_SCHEMA} CASCADE")
        cur.execute("DROP SCHEMA IF EXISTS supa_auth CASCADE")
        cur.execute("DROP SCHEMA IF EXISTS supa_storage CASCADE")
        cur.execute("DROP SCHEMA IF EXISTS supa_ext CASCADE")
        for role in TEST_ROLES:
            cur.execute(
                f"DO $$ BEGIN "
                f"  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{role}') THEN "
                f"    DROP ROLE {role}; "
                f"  END IF; "
                f"END $$"
            )
        cur.execute("CREATE ROLE supa_anon NOLOGIN")
        cur.execute("CREATE ROLE supa_authenticated NOLOGIN")
        cur.execute("CREATE ROLE supa_service_role NOLOGIN BYPASSRLS")

        cur.execute(f"CREATE SCHEMA {TEST_SCHEMA}")
        cur.execute("CREATE SCHEMA supa_auth")
        cur.execute("CREATE SCHEMA supa_storage")
        cur.execute("CREATE SCHEMA supa_ext")

        cur.execute(f"CREATE TYPE {TEST_SCHEMA}.doc_status AS ENUM ('draft', 'published', 'archived')")

        cur.execute(f"""
            CREATE TABLE {TEST_SCHEMA}.orgs (
                id integer PRIMARY KEY,
                slug text NOT NULL UNIQUE,
                meta jsonb NOT NULL DEFAULT '{{}}'::jsonb
            )
        """)
        cur.execute(f"""
            CREATE TABLE {TEST_SCHEMA}.docs (
                id integer PRIMARY KEY,
                org_id integer NOT NULL REFERENCES {TEST_SCHEMA}.orgs(id) ON DELETE CASCADE,
                owner_id text NOT NULL,
                title text NOT NULL,
                status {TEST_SCHEMA}.doc_status NOT NULL DEFAULT 'draft',
                is_public boolean NOT NULL DEFAULT false,
                tags text[] NOT NULL DEFAULT '{{}}',
                body jsonb NOT NULL DEFAULT '{{}}'::jsonb,
                score numeric(10,2) NOT NULL DEFAULT 0,
                updated_at timestamptz NOT NULL DEFAULT now(),
                CONSTRAINT docs_title_nonempty CHECK (length(title) > 0)
            )
        """)
        cur.execute(f"COMMENT ON TABLE {TEST_SCHEMA}.docs IS 'User documents'")
        cur.execute(f"COMMENT ON COLUMN {TEST_SCHEMA}.docs.title IS 'Document title'")

        cur.execute(f"""
            CREATE TABLE supa_storage.objects (
                id integer PRIMARY KEY,
                bucket_id text NOT NULL,
                name text NOT NULL,
                owner_id text NOT NULL,
                metadata jsonb NOT NULL DEFAULT '{{}}'::jsonb
            )
        """)

        cur.execute(f"""
            CREATE VIEW {TEST_SCHEMA}.public_docs AS
            SELECT id, owner_id, title, status, is_public
            FROM {TEST_SCHEMA}.docs
            WHERE is_public = true
        """)
        cur.execute(f"""
            CREATE MATERIALIZED VIEW {TEST_SCHEMA}.doc_counts AS
            SELECT org_id, count(*)::bigint AS cnt
            FROM {TEST_SCHEMA}.docs
            GROUP BY org_id
        """)

        cur.execute(f"""
            CREATE OR REPLACE FUNCTION supa_auth.jwt() RETURNS jsonb
            LANGUAGE sql STABLE AS $$
              SELECT COALESCE(NULLIF(current_setting('request.jwt.claims', true), ''), '{{}}')::jsonb
            $$
        """)
        cur.execute(f"""
            CREATE OR REPLACE FUNCTION supa_auth.uid() RETURNS text
            LANGUAGE sql STABLE AS $$
              SELECT supa_auth.jwt()->>'sub'
            $$
        """)
        cur.execute(f"""
            CREATE OR REPLACE FUNCTION {TEST_SCHEMA}.touch_updated_at() RETURNS trigger
            LANGUAGE plpgsql AS $$
            BEGIN
              NEW.updated_at := clock_timestamp();
              RETURN NEW;
            END;
            $$
        """)
        cur.execute(f"""
            CREATE TRIGGER trg_docs_updated_at
            BEFORE UPDATE ON {TEST_SCHEMA}.docs
            FOR EACH ROW EXECUTE FUNCTION {TEST_SCHEMA}.touch_updated_at()
        """)
        cur.execute(f"""
            CREATE OR REPLACE FUNCTION {TEST_SCHEMA}.doc_summary(p_id integer) RETURNS text
            LANGUAGE sql STABLE AS $$
              SELECT title || ':' || status::text FROM {TEST_SCHEMA}.docs WHERE id = p_id
            $$
        """)

        # Seed rows.
        cur.execute(
            f"INSERT INTO {TEST_SCHEMA}.orgs (id, slug, meta) VALUES "
            f"(1, 'acme', '{{\"tier\":\"pro\",\"regions\":[\"us\",\"eu\"]}}'::jsonb), "
            f"(2, 'beta', '{{\"tier\":\"free\",\"regions\":[\"ap\"]}}'::jsonb)"
        )
        cur.execute(
            f"INSERT INTO {TEST_SCHEMA}.docs (id, org_id, owner_id, title, status, is_public, tags, body, score) VALUES "
            f"(1, 1, 'user-a', 'Public Guide', 'published', true, ARRAY['docs','public'], '{{\"views\":10,\"nested\":{{\"ok\":true}}}}'::jsonb, 12.50), "
            f"(2, 1, 'user-a', 'Alice Secret', 'draft', false, ARRAY['private'], '{{\"views\":1}}'::jsonb, 3.25), "
            f"(3, 2, 'user-b', 'Bob Draft', 'draft', false, ARRAY['team'], '{{\"views\":5}}'::jsonb, 7.00)"
        )
        cur.execute(f"REFRESH MATERIALIZED VIEW {TEST_SCHEMA}.doc_counts")

        # Grants & RLS.
        cur.execute(f"GRANT USAGE ON SCHEMA {TEST_SCHEMA}, supa_auth, supa_storage TO supa_anon, supa_authenticated, supa_service_role")
        cur.execute(f"GRANT SELECT ON {TEST_SCHEMA}.orgs, {TEST_SCHEMA}.docs, {TEST_SCHEMA}.public_docs TO supa_anon")
        cur.execute(f"GRANT SELECT, INSERT, UPDATE, DELETE ON {TEST_SCHEMA}.docs TO supa_authenticated, supa_service_role")
        cur.execute(f"GRANT SELECT ON {TEST_SCHEMA}.orgs, {TEST_SCHEMA}.public_docs TO supa_authenticated, supa_service_role")
        cur.execute("GRANT SELECT, INSERT, UPDATE, DELETE ON supa_storage.objects TO supa_authenticated, supa_service_role")

        cur.execute(f"ALTER TABLE {TEST_SCHEMA}.docs ENABLE ROW LEVEL SECURITY")
        cur.execute(f"""
            CREATE POLICY docs_anon_read ON {TEST_SCHEMA}.docs
            FOR SELECT TO supa_anon USING (is_public = true)
        """)
        cur.execute(f"""
            CREATE POLICY docs_auth_read ON {TEST_SCHEMA}.docs
            FOR SELECT TO supa_authenticated USING (is_public = true OR owner_id = supa_auth.uid())
        """)
        cur.execute(f"""
            CREATE POLICY docs_auth_insert ON {TEST_SCHEMA}.docs
            FOR INSERT TO supa_authenticated WITH CHECK (owner_id = supa_auth.uid())
        """)
        cur.execute(f"""
            CREATE POLICY docs_auth_update ON {TEST_SCHEMA}.docs
            FOR UPDATE TO supa_authenticated
            USING (owner_id = supa_auth.uid())
            WITH CHECK (owner_id = supa_auth.uid())
        """)
        cur.execute(f"""
            CREATE POLICY docs_auth_delete ON {TEST_SCHEMA}.docs
            FOR DELETE TO supa_authenticated USING (owner_id = supa_auth.uid())
        """)

        cur.execute("ALTER TABLE supa_storage.objects ENABLE ROW LEVEL SECURITY")
        cur.execute("""
            CREATE POLICY storage_auth_all ON supa_storage.objects
            FOR ALL TO supa_authenticated
            USING (owner_id = supa_auth.uid())
            WITH CHECK (owner_id = supa_auth.uid())
        """)
    conn.commit()


def cleanup_fixture(conn: psycopg.Connection) -> None:
    try:
        conn.rollback()
    except Exception:
        pass
    with conn.cursor() as cur:
        cur.execute(f"DROP SCHEMA IF EXISTS {TEST_SCHEMA} CASCADE")
        cur.execute("DROP SCHEMA IF EXISTS supa_auth CASCADE")
        cur.execute("DROP SCHEMA IF EXISTS supa_storage CASCADE")
        cur.execute("DROP SCHEMA IF EXISTS supa_ext CASCADE")
        for role in TEST_ROLES:
            cur.execute(
                f"DO $$ BEGIN "
                f"  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{role}') THEN "
                f"    DROP ROLE {role}; "
                f"  END IF; "
                f"END $$"
            )
    conn.commit()


def compare_catalog_query(
    pg: psycopg.Connection,
    ora: psycopg.Connection,
    sql: str,
    *,
    check_rows: bool = True,
) -> str:
    with pg.cursor() as pc, ora.cursor() as oc:
        pc.execute(sql)
        pg_cols = [d.name for d in (pc.description or ())]
        pg_rows = normalize_rows(pc.fetchall())

        oc.execute(sql)
        ora_cols = [d.name for d in (oc.description or ())]
        ora_rows = normalize_rows(oc.fetchall())

    assert pg_cols == ora_cols, f"column mismatch:\n  pgarbor={pg_cols}\n  oracle ={ora_cols}"
    if check_rows:
        assert pg_rows == ora_rows, (
            f"row mismatch ({len(pg_rows)} vs {len(ora_rows)}):\n"
            f"  pgarbor={pg_rows[:5]}\n  oracle ={ora_rows[:5]}"
        )
    pg.commit()
    ora.commit()
    return f"{len(pg_cols)} cols, {len(pg_rows)} rows"


def run_postgrest_introspection(runner: Runner, pg: psycopg.Connection, ora: psycopg.Connection) -> None:
    queries: list[tuple[str, str, bool]] = [
        (
            "pg_namespace",
            f"SELECT nspname FROM pg_namespace WHERE nspname IN ('{TEST_SCHEMA}','supa_auth','supa_storage','supa_ext') ORDER BY nspname",
            True,
        ),
        (
            "pg_class_relations",
            f"""
            SELECT c.relname, c.relkind::text, c.relrowsecurity, c.relforcerowsecurity
            FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = '{TEST_SCHEMA}' AND c.relkind IN ('r','v','m')
            ORDER BY c.relname
            """,
            True,
        ),
        (
            "pg_attribute_columns",
            f"""
            SELECT c.relname, a.attname, a.attnum, a.attnotnull, a.atthasdef,
                   format_type(a.atttypid, a.atttypmod) AS formatted_type
            FROM pg_attribute a
            JOIN pg_class c ON c.oid = a.attrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = '{TEST_SCHEMA}' AND c.relname = 'docs'
              AND a.attnum > 0 AND NOT a.attisdropped
            ORDER BY a.attnum
            """,
            True,
        ),
        (
            "pg_constraint_keys_checks",
            f"""
            SELECT c.relname, con.conname, con.contype::text,
                   pg_get_constraintdef(con.oid) AS condef
            FROM pg_constraint con
            JOIN pg_class c ON c.oid = con.conrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = '{TEST_SCHEMA}'
            ORDER BY c.relname, con.conname
            """,
            True,
        ),
        (
            "pg_proc_functions",
            f"""
            SELECT n.nspname, p.proname, p.prokind::text, p.pronargs,
                   pg_get_function_identity_arguments(p.oid) AS identity_args
            FROM pg_proc p
            JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname IN ('{TEST_SCHEMA}', 'supa_auth')
            ORDER BY n.nspname, p.proname
            """,
            True,
        ),
        (
            "pg_description_comments",
            f"""
            SELECT c.relname, d.objsubid, d.description
            FROM pg_description d
            JOIN pg_class c ON c.oid = d.objoid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = '{TEST_SCHEMA}'
            ORDER BY c.relname, d.objsubid
            """,
            True,
        ),
        (
            "pg_type_and_pg_enum",
            f"""
            SELECT t.typname, t.typtype::text, e.enumlabel, e.enumsortorder
            FROM pg_type t
            JOIN pg_namespace n ON n.oid = t.typnamespace
            LEFT JOIN pg_enum e ON e.enumtypid = t.oid
            WHERE n.nspname = '{TEST_SCHEMA}' AND t.typname = 'doc_status'
            ORDER BY e.enumsortorder
            """,
            True,
        ),
        (
            "pg_views",
            f"""
            SELECT schemaname, viewname
            FROM pg_views
            WHERE schemaname = '{TEST_SCHEMA}'
            ORDER BY viewname
            """,
            True,
        ),
        (
            "pg_matviews",
            f"""
            SELECT schemaname, matviewname, ispopulated
            FROM pg_matviews
            WHERE schemaname = '{TEST_SCHEMA}'
            ORDER BY matviewname
            """,
            True,
        ),
        (
            "pg_roles",
            """
            SELECT rolname, rolsuper, rolcanlogin, rolbypassrls
            FROM pg_roles
            WHERE rolname IN ('supa_anon','supa_authenticated','supa_service_role')
            ORDER BY rolname
            """,
            True,
        ),
        (
            "pg_class_full_shape",
            "SELECT oid, relname, relnamespace, reltype, relkind, relrowsecurity, relforcerowsecurity, relhasindex FROM pg_class LIMIT 0",
            False,
        ),
        (
            "pg_proc_full_shape",
            "SELECT oid, proname, pronamespace, proowner, prolang, provolatile, prokind, proargtypes, prorettype FROM pg_proc LIMIT 0",
            False,
        ),
        (
            "pg_views_full_shape",
            "SELECT schemaname, viewname, viewowner, definition FROM pg_views LIMIT 0",
            False,
        ),
        (
            "pg_matviews_full_shape",
            "SELECT schemaname, matviewname, matviewowner, tablespace, hasindexes, ispopulated, definition FROM pg_matviews LIMIT 0",
            False,
        ),
        (
            "pg_roles_full_shape",
            "SELECT rolname, rolsuper, rolinherit, rolcreaterole, rolcreatedb, rolcanlogin, rolreplication, rolbypassrls, rolconnlimit, rolvaliduntil, oid FROM pg_roles LIMIT 0",
            False,
        ),
        (
            "postgrest_fk_relationship_query",
            f"""
            SELECT
              con.conname,
              ns1.nspname AS src_schema,
              rel1.relname AS src_table,
              att1.attname AS src_col,
              ns2.nspname AS dst_schema,
              rel2.relname AS dst_table,
              att2.attname AS dst_col
            FROM pg_constraint con
            JOIN pg_class rel1 ON rel1.oid = con.conrelid
            JOIN pg_namespace ns1 ON ns1.oid = rel1.relnamespace
            JOIN pg_class rel2 ON rel2.oid = con.confrelid
            JOIN pg_namespace ns2 ON ns2.oid = rel2.relnamespace
            JOIN LATERAL unnest(con.conkey, con.confkey) AS k(src_attnum, dst_attnum) ON true
            JOIN pg_attribute att1 ON att1.attrelid = con.conrelid AND att1.attnum = k.src_attnum
            JOIN pg_attribute att2 ON att2.attrelid = con.confrelid AND att2.attnum = k.dst_attnum
            WHERE con.contype = 'f' AND ns1.nspname = '{TEST_SCHEMA}'
            ORDER BY con.conname, src_col
            """,
            True,
        ),
        (
            "pg_policies_view",
            f"""
            SELECT schemaname, tablename, policyname, permissive, roles, cmd, qual, with_check
            FROM pg_policies
            WHERE schemaname IN ('{TEST_SCHEMA}', 'supa_storage')
            ORDER BY schemaname, tablename, policyname
            """,
            True,
        ),
        (
            "pg_indexes_view",
            f"""
            SELECT schemaname, tablename, indexname
            FROM pg_indexes
            WHERE schemaname = '{TEST_SCHEMA}'
            ORDER BY tablename, indexname
            """,
            True,
        ),
        (
            "information_schema_columns",
            f"""
            SELECT table_name, column_name, ordinal_position, is_nullable, data_type, udt_name
            FROM information_schema.columns
            WHERE table_schema = '{TEST_SCHEMA}' AND table_name = 'docs'
            ORDER BY ordinal_position
            """,
            True,
        ),
        (
            "information_schema_table_privileges",
            f"""
            SELECT grantee, table_name, privilege_type
            FROM information_schema.table_privileges
            WHERE table_schema = '{TEST_SCHEMA}' AND table_name = 'docs'
              AND grantee IN ('supa_anon', 'supa_authenticated', 'supa_service_role')
            ORDER BY grantee, privilege_type
            """,
            True,
        ),
        (
            "has_table_privilege_checks",
            f"""
            SELECT
              has_table_privilege('supa_anon', '{TEST_SCHEMA}.docs', 'SELECT'),
              has_table_privilege('supa_anon', '{TEST_SCHEMA}.docs', 'INSERT'),
              has_table_privilege('supa_authenticated', '{TEST_SCHEMA}.docs', 'INSERT'),
              has_schema_privilege('supa_anon', '{TEST_SCHEMA}', 'USAGE')
            """,
            True,
        ),
    ]
    for name, sql, check_rows in queries:
        runner.run(
            "postgrest",
            name,
            lambda s=sql, cr=check_rows: compare_catalog_query(pg, ora, s, check_rows=cr),
        )


def run_supabase_rls_and_extensions(runner: Runner, pg: psycopg.Connection, ora: psycopg.Connection) -> None:
    def check_rls_matrix(conn: psycopg.Connection) -> None:
        # 1. anon sees only public rows.
        with conn.transaction():
            with conn.cursor() as cur:
                cur.execute("SET LOCAL ROLE supa_anon")
                cur.execute(f"SELECT id FROM {TEST_SCHEMA}.docs ORDER BY id")
                rows = [r[0] for r in cur.fetchall()]
                assert rows == [1], f"anon saw {rows}, expected [1]"

        # 2. authenticated user-a sees public + own rows, can insert own, CANNOT insert/update user-b's row.
        with conn.transaction():
            with conn.cursor() as cur:
                cur.execute("SET LOCAL request.jwt.claims = '{\"sub\":\"user-a\",\"role\":\"authenticated\"}'")
                cur.execute("SET LOCAL ROLE supa_authenticated")
                cur.execute("SELECT supa_auth.uid()")
                assert cur.fetchone() == ("user-a",), "auth.uid() mismatch"
                cur.execute(f"SELECT id FROM {TEST_SCHEMA}.docs ORDER BY id")
                rows = [r[0] for r in cur.fetchall()]
                assert rows == [1, 2], f"authenticated user-a saw {rows}, expected [1, 2]"
                cur.execute(
                    f"INSERT INTO {TEST_SCHEMA}.docs (id, org_id, owner_id, title, is_public) "
                    f"VALUES (10, 1, 'user-a', 'Alice New', false)"
                )
                cur.execute(f"SELECT count(*) FROM {TEST_SCHEMA}.docs WHERE id = 10")
                assert cur.fetchone() == (1,)
                # WITH CHECK violation: inserting row owned by user-b must raise 42501.
                sp_failed = False
                try:
                    with conn.transaction():
                        cur.execute(
                            f"INSERT INTO {TEST_SCHEMA}.docs (id, org_id, owner_id, title, is_public) "
                            f"VALUES (11, 2, 'user-b', 'Spoof', false)"
                        )
                except psycopg.errors.InsufficientPrivilege:
                    sp_failed = True
                assert sp_failed, "expected RLS WITH CHECK InsufficientPrivilege for spoofed owner_id"
                # UPDATE user-b row affects 0 rows under USING.
                cur.execute(f"UPDATE {TEST_SCHEMA}.docs SET title = 'Hacked' WHERE id = 3")
                assert cur.rowcount == 0, f"expected 0 updated rows for user-b doc, got {cur.rowcount}"
                # Storage RLS check.
                cur.execute("INSERT INTO supa_storage.objects (id, bucket_id, name, owner_id) VALUES (1, 'avatars', 'a.png', 'user-a')")
                cur.execute("SELECT id FROM supa_storage.objects")
                assert cur.fetchall() == [(1,)]
            raise RuntimeError("rollback probe")

    def run_rls_both() -> str:
        for label, conn in (("oracle", ora), ("pgarbor", pg)):
            conn.rollback()
            try:
                check_rls_matrix(conn)
            except RuntimeError as exc:
                if str(exc) != "rollback probe":
                    raise
            except Exception as exc:
                conn.rollback()
                raise AssertionError(f"{label}: {type(exc).__name__}: {exc}") from exc
            finally:
                conn.rollback()
        return "anon/auth/WITH CHECK/storage RLS match PG 18.7"

    runner.run("supabase", "rls_jwt_role_switching", run_rls_both)

    def check_service_role_bypass() -> str:
        for label, conn in (("oracle", ora), ("pgarbor", pg)):
            conn.rollback()
            with conn.transaction():
                with conn.cursor() as cur:
                    cur.execute("SET LOCAL ROLE supa_service_role")
                    cur.execute(f"SELECT id FROM {TEST_SCHEMA}.docs ORDER BY id")
                    rows = [r[0] for r in cur.fetchall()]
                    assert rows == [1, 2, 3], f"{label}: service_role saw {rows}"
            conn.commit()
        return "BYPASSRLS sees all 3 rows"

    runner.run("supabase", "service_role_bypassrls", check_service_role_bypass)

    def run_trigger() -> str:
        for label, conn in (("oracle", ora), ("pgarbor", pg)):
            conn.rollback()
            try:
                with conn.transaction():
                    with conn.cursor() as cur:
                        cur.execute(f"SELECT updated_at FROM {TEST_SCHEMA}.docs WHERE id = 1")
                        before = cur.fetchone()[0]
                        time.sleep(0.02)
                        cur.execute(f"UPDATE {TEST_SCHEMA}.docs SET title = 'Public Guide v2' WHERE id = 1 RETURNING updated_at")
                        after = cur.fetchone()[0]
                        assert after > before, f"{label}: trigger did not advance updated_at ({before} -> {after})"
                    raise RuntimeError("rollback trigger")
            except RuntimeError as exc:
                if str(exc) != "rollback trigger":
                    raise
            finally:
                conn.rollback()
        return "BEFORE UPDATE trigger advances updated_at"

    runner.run("supabase", "trigger_updated_at", run_trigger)

    def check_jsonb_ops() -> str:
        sql = f"""
            SELECT
              id,
              body->'views' AS views_json,
              body->>'views' AS views_text,
              body @> '{{"nested":{{"ok":true}}}}'::jsonb AS has_nested,
              body ? 'views' AS has_key,
              jsonb_set(body, '{{views}}', '99'::jsonb)->>'views' AS updated_views,
              jsonb_build_object('id', id, 'title', title)->>'title' AS built_title
            FROM {TEST_SCHEMA}.docs
            ORDER BY id
        """
        return compare_catalog_query(pg, ora, sql, check_rows=True)

    runner.run("supabase", "jsonb_operators_and_functions", check_jsonb_ops)

    def check_jsonb_agg_and_elements() -> str:
        sql = f"""
            SELECT o.slug,
                   jsonb_agg(elem ORDER BY elem) AS regions
            FROM {TEST_SCHEMA}.orgs o,
                 jsonb_array_elements_text(o.meta->'regions') AS elem
            GROUP BY o.slug
            ORDER BY o.slug
        """
        return compare_catalog_query(pg, ora, sql, check_rows=True)

    runner.run("supabase", "jsonb_agg_and_array_elements", check_jsonb_agg_and_elements)

    # Extensions: ensure each works identically on PGArbor (and on oracle if available in container).
    for ext, test_fn_desc, check_sql in [
        (
            "pgcrypto",
            "gen_salt/crypt/digest/hmac",
            """
            WITH s AS (SELECT gen_salt('bf', 4) AS salt)
            SELECT
              crypt('s3cret', s.salt) = crypt('s3cret', crypt('s3cret', s.salt)) AS bc_check,
              encode(digest('hello', 'sha256'), 'hex') AS sha256_hex,
              encode(hmac('hello', 'key', 'sha256'), 'hex') AS hmac_hex
            FROM s
            """,
        ),
        (
            "uuid-ossp",
            "uuid_generate_v4",
            "SELECT length(uuid_generate_v4()::text) = 36 AS valid_len",
        ),
        (
            "pg_trgm",
            "similarity/%/show_trgm",
            """
            SELECT
              similarity('supabase', 'supabse') > 0.4 AS sim_ok,
              ('supabase' % 'supabse') AS op_ok,
              array_length(show_trgm('abc'), 1) > 0 AS trgm_ok
            """,
        ),
        (
            "pg_stat_statements",
            "pg_stat_statements view",
            "SELECT count(*) >= 0 AS ok FROM pg_stat_statements",
        ),
    ]:
        def run_ext(e: str = ext, sql: str = check_sql) -> str:
            try:
                with pg.cursor() as cur:
                    cur.execute(f'CREATE EXTENSION IF NOT EXISTS "{e}"')
                pg.commit()
                with pg.cursor() as cur:
                    cur.execute(sql)
                    pg_row = cur.fetchone()
                pg.commit()
            except Exception:
                pg.rollback()
                raise
            assert pg_row is not None and all(bool(x) for x in pg_row), f"pgarbor {e} returned {pg_row!r}"
            # Verify against oracle when extension is installed/available there.
            ora_ok = True
            try:
                with ora.cursor() as ocur:
                    ocur.execute(f'CREATE EXTENSION IF NOT EXISTS "{e}"')
                ora.commit()
                with ora.cursor() as ocur:
                    ocur.execute(sql)
                    ora_row = ocur.fetchone()
                ora.commit()
                if e == "pgcrypto":
                    # Compare deterministic digest & hmac hex (skip random salt check bool).
                    assert pg_row[1:] == ora_row[1:], f"digest/hmac mismatch: pg={pg_row} ora={ora_row}"
            except psycopg.errors.ObjectNotInPrerequisiteState:
                ora.rollback()
                ora_ok = False
            except psycopg.errors.UndefinedFile:
                ora.rollback()
                ora_ok = False
            note = "matched PG 18.7" if ora_ok else "pgarbor ok (ext not preloaded on oracle)"
            return note

        runner.run("extensions", f"{ext} ({test_fn_desc})", run_ext)


def _encode_vector_binary(vals: list[float]) -> bytes:
    """Encode a pgvector binary payload: u16 BE dim, u16 BE unused=0, [f32 BE; dim]."""
    return struct.pack(f">HH{len(vals)}f", len(vals), 0, *vals)


def _decode_vector_binary(data: bytes) -> list[float]:
    """Decode a pgvector binary payload into float values."""
    dim, unused = struct.unpack_from(">HH", data, 0)
    assert unused == 0, f"unexpected pgvector unused header field: {unused}"
    assert len(data) == 4 + 4 * dim, f"unexpected pgvector binary length {len(data)} for dim={dim}"
    return list(struct.unpack_from(f">{dim}f", data, 4))


def run_pgvector_ai_checks(runner: Runner, pgarbor_dsn: str) -> None:
    """Verify PGArbor native Rust pgvector 0.8 + HNSW + iterative_scan + RLS + binary wire roundtrip.

    Does not require the PG 18.7 oracle container to have pgvector installed, and does not rely on
    vector(n) typmod syntax so it remains compatible while typmod support lands independently.
    """
    def check_extension_and_ops() -> str:
        with psycopg.connect(pgarbor_dsn) as conn:
            with conn.cursor() as cur:
                cur.execute("CREATE EXTENSION IF NOT EXISTS vector")
                cur.execute("SELECT extversion FROM pg_extension WHERE extname = 'vector'")
                ver = cur.fetchone()
                assert ver is not None and ver[0].startswith("0.8"), f"unexpected vector extversion: {ver!r}"
                cur.execute(
                    "SELECT "
                    "'[0,0]'::vector <-> '[3,4]'::vector, "
                    "'[1,0]'::vector <=> '[0,1]'::vector, "
                    "'[1,2]'::vector <#> '[3,4]'::vector, "
                    "'[1,2]'::vector <+> '[4,-2]'::vector"
                )
                l2, cos, neg_ip, l1 = cur.fetchone()
                assert math.isclose(l2, 5.0, abs_tol=1e-6), f"bad <->: {l2}"
                assert math.isclose(cos, 1.0, abs_tol=1e-6), f"bad <=>: {cos}"
                assert math.isclose(neg_ip, -11.0, abs_tol=1e-6), f"bad <#>: {neg_ip}"
                assert math.isclose(l1, 7.0, abs_tol=1e-6), f"bad <+>: {l1}"
            conn.commit()
        return f"vector {ver[0]}, <->/<=>/<#>/<+> verified"

    runner.run("ai_pgvector", "extension_and_distance_ops", check_extension_and_ops)

    def check_binary_vector_roundtrip() -> str:
        with psycopg.connect(pgarbor_dsn) as conn:
            with conn.cursor() as cur:
                cur.execute("CREATE EXTENSION IF NOT EXISTS vector")
                cur.execute("SELECT oid FROM pg_type WHERE typname = 'vector'")
                row = cur.fetchone()
                assert row is not None, "vector type missing from pg_type"
                vec_oid = int(row[0])
            conn.commit()

            class VectorBinaryDumper(psycopg.adapt.Dumper):
                format = psycopg.pq.Format.BINARY
                oid = vec_oid

                def dump(self, obj: list[float]) -> bytes:
                    return _encode_vector_binary(obj)

            class VectorBinaryLoader(psycopg.adapt.Loader):
                format = psycopg.pq.Format.BINARY

                def load(self, data: bytes) -> list[float]:
                    return _decode_vector_binary(bytes(data))

            conn.adapters.register_dumper(list, VectorBinaryDumper)
            conn.adapters.register_loader(vec_oid, VectorBinaryLoader)

            sample = [1.0, -2.5, 3.25]
            with conn.cursor(binary=True) as cur:
                cur.execute("SELECT %s::vector", (sample,), binary=True)
                got = cur.fetchone()[0]
                assert len(got) == len(sample), f"vector binary len mismatch: {got!r}"
                assert all(math.isclose(a, b, abs_tol=1e-6) for a, b in zip(got, sample)), (
                    f"vector binary mismatch: {got!r} != {sample!r}"
                )
            conn.commit()
        return f"oid={vec_oid}, binary send/recv roundtrip OK"

    runner.run("ai_pgvector", "binary_vector_wire_roundtrip", check_binary_vector_roundtrip)

    def check_hnsw_iterative_scan_and_rls() -> str:
        with psycopg.connect(pgarbor_dsn) as conn:
            try:
                with conn.cursor() as cur:
                    cur.execute("CREATE EXTENSION IF NOT EXISTS vector")
                    cur.execute(f"DROP TABLE IF EXISTS {TEST_SCHEMA}.ai_docs CASCADE")
                    cur.execute(
                        f"CREATE TABLE {TEST_SCHEMA}.ai_docs ("
                        f"  id int PRIMARY KEY, owner_id text NOT NULL, cat text NOT NULL, emb vector"
                        f")"
                    )
                    for i in range(120):
                        angle = i * 2.0 * math.pi / 120.0
                        cat = "rare" if i % 12 == 0 else "common"
                        owner = "user-a" if i % 10 == 0 else "user-b"
                        emb = f"[{math.cos(angle):.6f},{math.sin(angle):.6f}]"
                        cur.execute(
                            f"INSERT INTO {TEST_SCHEMA}.ai_docs (id, owner_id, cat, emb) VALUES (%s, %s, %s, %s::vector)",
                            (i, owner, cat, emb),
                        )
                    cur.execute(
                        f"CREATE INDEX ai_docs_emb_hnsw ON {TEST_SCHEMA}.ai_docs USING hnsw (emb vector_cosine_ops)"
                    )
                    cur.execute("SET LOCAL hnsw.ef_search = 10")
                    cur.execute("SET LOCAL hnsw.iterative_scan = relaxed_order")
                    cur.execute(
                        f"EXPLAIN SELECT id FROM {TEST_SCHEMA}.ai_docs ORDER BY emb <=> '[1,0]'::vector LIMIT 5"
                    )
                    plan_text = "\n".join(r[0] for r in cur.fetchall())
                    assert "Index Scan using ai_docs_emb_hnsw" in plan_text, (
                        f"expected HNSW Index Scan, got:\n{plan_text}"
                    )
                    cur.execute(
                        f"SELECT id FROM {TEST_SCHEMA}.ai_docs "
                        f"WHERE cat = 'rare' ORDER BY emb <=> '[1,0]'::vector LIMIT 5"
                    )
                    rare_ids = [r[0] for r in cur.fetchall()]
                    assert len(rare_ids) == 5, f"expected 5 rare rows, got {rare_ids}"
                    assert all(rid % 12 == 0 for rid in rare_ids), f"unexpected rare ids: {rare_ids}"

                    # Combine HNSW iterative_scan with RLS policy.
                    cur.execute(f"ALTER TABLE {TEST_SCHEMA}.ai_docs ENABLE ROW LEVEL SECURITY")
                    cur.execute(
                        f"CREATE POLICY ai_docs_auth_read ON {TEST_SCHEMA}.ai_docs "
                        f"FOR SELECT TO supa_authenticated USING (owner_id = supa_auth.uid())"
                    )
                    cur.execute(f"GRANT SELECT ON {TEST_SCHEMA}.ai_docs TO supa_authenticated")
                    cur.execute("SET LOCAL request.jwt.claims = '{\"sub\":\"user-a\",\"role\":\"authenticated\"}'")
                    cur.execute("SET LOCAL ROLE supa_authenticated")
                    cur.execute(
                        f"SELECT id FROM {TEST_SCHEMA}.ai_docs ORDER BY emb <=> '[1,0]'::vector LIMIT 5"
                    )
                    rls_ids = [r[0] for r in cur.fetchall()]
                    assert len(rls_ids) == 5, f"expected 5 RLS-visible rows, got {rls_ids}"
                    assert all(rid % 10 == 0 for rid in rls_ids), f"unexpected RLS ids: {rls_ids}"
                conn.rollback()
            except Exception:
                conn.rollback()
                raise
        return "HNSW Index Scan + iterative_scan=relaxed_order (WHERE + RLS) OK"

    runner.run("ai_pgvector", "hnsw_iterative_scan_where_and_rls", check_hnsw_iterative_scan_and_rls)


def run_listen_notify(runner: Runner, pgarbor_dsn: str) -> None:
    def check() -> str:
        received: list[tuple[str, str]] = []
        ready = threading.Event()

        def listener() -> None:
            with psycopg.connect(pgarbor_dsn, autocommit=True) as lconn:
                lconn.execute("LISTEN supa_realtime")
                ready.set()
                for n in lconn.notifies(timeout=5.0, stop_after=2):
                    received.append((n.channel, n.payload))

        t = threading.Thread(target=listener, daemon=True)
        t.start()
        assert ready.wait(timeout=5.0), "listener failed to become ready"
        time.sleep(0.1)
        with psycopg.connect(pgarbor_dsn, autocommit=True) as sconn:
            sconn.execute("NOTIFY supa_realtime, '{\"op\":\"INSERT\",\"id\":1}'")
            sconn.execute("SELECT pg_notify('supa_realtime', '{\"op\":\"UPDATE\",\"id\":1}')")
        t.join(timeout=6.0)
        assert received == [
            ("supa_realtime", '{"op":"INSERT","id":1}'),
            ("supa_realtime", '{"op":"UPDATE","id":1}'),
        ], f"unexpected notifications: {received!r}"
        return "2 notifications delivered"

    runner.run("realtime", "listen_notify_two_connections", check)


def run_driver_wire_checks(runner: Runner, pgarbor_dsn: str, ora_dsn: str) -> None:
    def check_binary_wire() -> str:
        uid = uuid.UUID("11111111-2222-4333-8444-555555555555")
        ts = datetime.datetime(2026, 5, 1, 12, 34, 56, 789000, tzinfo=datetime.timezone.utc)
        payload = {"k": "v", "nums": [1, 2, 3], "ok": True}
        num = decimal.Decimal("123456.78")
        raw = b"\x00\x01\x02\xfe\xff"
        sql = (
            "SELECT "
            "%s::bool, %s::int2, %s::int4, %s::int8, %s::float4, %s::float8, "
            "%s::numeric(10,2), %s::text, %s::bytea, %s::uuid, %s::jsonb, "
            "%s::timestamptz, %s::int4[], %s::text[]"
        )
        params = (
            True, 12, 123456, 9876543210, 1.5, 3.14159265,
            num, "héllo 🚀", raw, uid, psycopg.types.json.Jsonb(payload),
            ts, [1, 2, 3], ["alpha", "beta"],
        )
        results = {}
        for label, dsn in (("oracle", ora_dsn), ("pgarbor", pgarbor_dsn)):
            with psycopg.connect(dsn) as conn:
                with conn.cursor(binary=True) as cur:
                    cur.execute(sql, params, binary=True)
                    row = cur.fetchone()
                    assert row is not None
                    results[label] = row
        pg_row, ora_row = results["pgarbor"], results["oracle"]
        assert len(pg_row) == len(ora_row), f"length mismatch: {len(pg_row)} vs {len(ora_row)}"
        for i, (pv, ov) in enumerate(zip(pg_row, ora_row)):
            assert normalize_val(pv) == normalize_val(ov), f"col {i} mismatch: pgarbor={pv!r} oracle={ov!r}"
        return f"{len(pg_row)} binary types matched PG 18.7"

    runner.run("driver", "psycopg3_binary_wire_protocol", check_binary_wire)

    def check_pgbouncer_reuse() -> str:
        # Simulate PgBouncer transaction-mode reuse: prepared statements reused across transactions,
        # unnamed statement reused with varying values/types, and DEALLOCATE ALL cleanup.
        with psycopg.connect(pgarbor_dsn, prepare_threshold=0) as conn:
            for tx in range(1, 5):
                with conn.transaction():
                    with conn.cursor() as cur:
                        cur.execute(
                            f"SELECT id, title FROM {TEST_SCHEMA}.docs WHERE id = %s",
                            (1 if tx % 2 else 2,),
                            prepare=True,
                        )
                        row = cur.fetchone()
                        assert row == ((1, "Public Guide") if tx % 2 else (2, "Alice Secret")), row
            with conn.cursor() as cur:
                # Unnamed statement reuse with different parameter types.
                cur.execute("SELECT %s::int4 + 1", (41,), prepare=False)
                assert cur.fetchone() == (42,)
                cur.execute("SELECT %s::text || '!'", ("hi",), prepare=False)
                assert cur.fetchone() == ("hi!",)
                cur.execute("DEALLOCATE ALL")
                cur.execute(f"SELECT count(*) FROM {TEST_SCHEMA}.docs")
                assert cur.fetchone() == (3,)
            conn.commit()
        return "prepared reuse + unnamed retype + DEALLOCATE ALL"

    runner.run("driver", "pgbouncer_statement_reuse", check_pgbouncer_reuse)


def _dsn_parts(dsn: str) -> tuple[dict[str, str], str]:
    """Parse DSN into (env, safe_dsn_without_password)."""
    u = urllib.parse.urlparse(dsn)
    env: dict[str, str] = {}
    if u.password is not None:
        env["PGPASSWORD"] = urllib.parse.unquote(u.password)
    host = u.hostname or "127.0.0.1"
    port = u.port or 5432
    user = urllib.parse.unquote(u.username) if u.username else "postgres"
    db = (u.path or "/postgres").lstrip("/") or "postgres"
    safe = f"postgresql://{user}@{host}:{port}/{db}"
    return env, safe


def _pg_tool_runner(tool: str, docker_container: str | None) -> tuple[list[str], bool]:
    local = shutil.which(tool)
    if local:
        return [local], False
    if docker_container and shutil.which("docker"):
        return ["docker", "exec", "-i", docker_container, tool], True
    raise SkipCheck(f"{tool} not found locally and no docker container available")


def _docker_rewrite_host(dsn: str) -> str:
    """When running pg_dump/psql inside a Docker container, rewrite 127.0.0.1 -> host.docker.internal."""
    return dsn.replace("@127.0.0.1:", "@host.docker.internal:").replace("@localhost:", "@host.docker.internal:")


def run_bidirectional_pg_dump(
    runner: Runner,
    pgarbor_dsn: str,
    ora_dsn: str,
    docker_container: str | None,
) -> None:
    def run_cmd(tool: str, args: list[str], *, env_extra: dict[str, str], stdin_bytes: bytes | None = None) -> bytes:
        base, via_docker = _pg_tool_runner(tool, docker_container)
        cmd = list(base)
        if via_docker:
            # Pass PGPASSWORD via `env` inside docker exec.
            docker_prefix = base[:-1]
            bin_name = base[-1]
            env_flags: list[str] = []
            for k, v in env_extra.items():
                env_flags.extend(["-e", f"{k}={v}"])
            cmd = [*docker_prefix[:2], *env_flags, *docker_prefix[2:], bin_name]
        cmd.extend(args)
        env = {**os.environ, **env_extra} if not via_docker else os.environ.copy()
        proc = subprocess.run(cmd, input=stdin_bytes, capture_output=True, env=env)
        if proc.returncode != 0:
            raise RuntimeError(
                f"{tool} failed (rc={proc.returncode}):\n"
                f"stdout={proc.stdout.decode('utf-8', 'replace')[:600]}\n"
                f"stderr={proc.stderr.decode('utf-8', 'replace')[:600]}"
            )
        return proc.stdout

    def check_plain_bidirectional() -> str:
        pg_env, pg_safe = _dsn_parts(pgarbor_dsn)
        ora_env, ora_safe = _dsn_parts(ora_dsn)
        _, via_docker = _pg_tool_runner("pg_dump", docker_container)
        pg_target = _docker_rewrite_host(pg_safe) if via_docker else pg_safe
        ora_target = _docker_rewrite_host(ora_safe) if via_docker else ora_safe

        # 1. Dump from PGArbor -> restore into PG 18.7 oracle (clean target schema first).
        pg_dump_sql = run_cmd(
            "pg_dump",
            ["--no-owner", "--no-privileges", "-n", TEST_SCHEMA, pg_target],
            env_extra=pg_env,
        )
        assert len(pg_dump_sql) > 100, f"pg_dump from PGArbor too small: {len(pg_dump_sql)}"

        with psycopg.connect(ora_dsn) as oconn:
            with oconn.cursor() as cur:
                cur.execute(f"DROP SCHEMA IF EXISTS {TEST_SCHEMA} CASCADE")
            oconn.commit()
        run_cmd(
            "psql",
            ["-v", "ON_ERROR_STOP=1", ora_target],
            env_extra=ora_env,
            stdin_bytes=pg_dump_sql,
        )

        # Verify oracle rows match.
        with psycopg.connect(ora_dsn) as oconn:
            with oconn.cursor() as cur:
                cur.execute(f"SELECT id, title, status::text, is_public, score FROM {TEST_SCHEMA}.docs ORDER BY id")
                ora_docs = cur.fetchall()
                assert len(ora_docs) == 3, f"expected 3 docs on oracle after restore, got {ora_docs}"

        # 2. Dump from PG 18.7 oracle -> restore into PGArbor (clean target schema first).
        ora_dump_sql = run_cmd(
            "pg_dump",
            ["--no-owner", "--no-privileges", "-n", TEST_SCHEMA, ora_target],
            env_extra=ora_env,
        )
        assert len(ora_dump_sql) > 100, f"pg_dump from oracle too small: {len(ora_dump_sql)}"

        with psycopg.connect(pgarbor_dsn) as pconn:
            with pconn.cursor() as cur:
                cur.execute(f"DROP SCHEMA IF EXISTS {TEST_SCHEMA} CASCADE")
            pconn.commit()
        run_cmd(
            "psql",
            ["-v", "ON_ERROR_STOP=1", pg_target],
            env_extra=pg_env,
            stdin_bytes=ora_dump_sql,
        )

        with psycopg.connect(pgarbor_dsn) as pconn:
            with pconn.cursor() as cur:
                cur.execute(f"SELECT id, title, status::text, is_public, score FROM {TEST_SCHEMA}.docs ORDER BY id")
                pg_docs = cur.fetchall()
                assert pg_docs == ora_docs, f"docs mismatch after roundtrip: pg={pg_docs} ora={ora_docs}"

        return f"PGArbor({len(pg_dump_sql)}B) <-> PG18.7({len(ora_dump_sql)}B)"

    runner.run("pg_dump", "bidirectional_plain_sql_roundtrip", check_plain_bidirectional)

    def check_custom_format_roundtrip() -> str:
        pg_env, pg_safe = _dsn_parts(pgarbor_dsn)
        ora_env, ora_safe = _dsn_parts(ora_dsn)
        _, via_docker = _pg_tool_runner("pg_dump", docker_container)
        pg_target = _docker_rewrite_host(pg_safe) if via_docker else pg_safe
        ora_target = _docker_rewrite_host(ora_safe) if via_docker else ora_safe

        # Dump custom format (-Fc) from PGArbor -> pg_restore into PG 18.7.
        pg_fc = run_cmd(
            "pg_dump",
            ["-Fc", "--no-owner", "--no-privileges", "-n", TEST_SCHEMA, pg_target],
            env_extra=pg_env,
        )
        assert pg_fc.startswith(b"PGDMP"), "pg_dump -Fc did not emit PGDMP header"
        with psycopg.connect(ora_dsn) as oconn:
            with oconn.cursor() as cur:
                cur.execute(f"DROP SCHEMA IF EXISTS {TEST_SCHEMA} CASCADE")
            oconn.commit()
        run_cmd(
            "pg_restore",
            ["--no-owner", "--no-privileges", "-d", ora_target],
            env_extra=ora_env,
            stdin_bytes=pg_fc,
        )

        # Dump custom format (-Fc) from PG 18.7 -> pg_restore into PGArbor.
        ora_fc = run_cmd(
            "pg_dump",
            ["-Fc", "--no-owner", "--no-privileges", "-n", TEST_SCHEMA, ora_target],
            env_extra=ora_env,
        )
        with psycopg.connect(pgarbor_dsn) as pconn:
            with pconn.cursor() as cur:
                cur.execute(f"DROP SCHEMA IF EXISTS {TEST_SCHEMA} CASCADE")
            pconn.commit()
        run_cmd(
            "pg_restore",
            ["--no-owner", "--no-privileges", "-d", pg_target],
            env_extra=pg_env,
            stdin_bytes=ora_fc,
        )

        with psycopg.connect(pgarbor_dsn) as pconn, psycopg.connect(ora_dsn) as oconn:
            with pconn.cursor() as pc, oconn.cursor() as oc:
                pc.execute(f"SELECT id, title, score FROM {TEST_SCHEMA}.docs ORDER BY id")
                oc.execute(f"SELECT id, title, score FROM {TEST_SCHEMA}.docs ORDER BY id")
                assert pc.fetchall() == oc.fetchall()

        return f"PGArbor -Fc({len(pg_fc)}B) <-> PG18.7 -Fc({len(ora_fc)}B)"

    runner.run("pg_dump", "bidirectional_custom_format_pg_restore", check_custom_format_roundtrip)


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Supabase + PostgREST + Driver + pg_dump drop-in torture suite")
    p.add_argument("--pgarbor-dsn", required=True, help="Live PGArbor PostgreSQL DSN")
    p.add_argument("--oracle-dsn", required=True, help="Live PostgreSQL 18.7 oracle DSN")
    p.add_argument(
        "--docker-pg-container",
        default="pgarbor-harness-pg187",
        help="Docker container to invoke pg_dump/pg_restore/psql from when not installed locally",
    )
    p.add_argument("--keep", action="store_true", help="Leave test schema/roles in place after run")
    p.add_argument("--json", action="store_true", help="Emit JSON summary on stdout at the end")
    return p.parse_args()


def main() -> int:
    args = parse_args()
    runner = Runner()
    with psycopg.connect(args.pgarbor_dsn) as pg, psycopg.connect(args.oracle_dsn) as ora:
        try:
            runner.run("setup", "pgarbor_fixture", lambda: setup_fixture(pg, is_oracle=False))
            runner.run("setup", "oracle_fixture", lambda: setup_fixture(ora, is_oracle=True))
            if any(r.category == "setup" and r.status == "FAIL" for r in runner.results):
                return 1
            run_postgrest_introspection(runner, pg, ora)
            run_supabase_rls_and_extensions(runner, pg, ora)
            run_pgvector_ai_checks(runner, args.pgarbor_dsn)
        finally:
            if not args.keep:
                cleanup_fixture(pg)
                cleanup_fixture(ora)

    # Re-create fixture briefly for driver reuse & bidirectional pg_dump checks.
    with psycopg.connect(args.pgarbor_dsn) as pg, psycopg.connect(args.oracle_dsn) as ora:
        try:
            setup_fixture(pg, is_oracle=False)
            setup_fixture(ora, is_oracle=True)
            run_listen_notify(runner, args.pgarbor_dsn)
            run_driver_wire_checks(runner, args.pgarbor_dsn, args.oracle_dsn)
            run_bidirectional_pg_dump(runner, args.pgarbor_dsn, args.oracle_dsn, args.docker_pg_container)
        finally:
            if not args.keep:
                cleanup_fixture(pg)
                cleanup_fixture(ora)

    passed = sum(1 for r in runner.results if r.status == "PASS")
    failed = sum(1 for r in runner.results if r.status == "FAIL")
    skipped = sum(1 for r in runner.results if r.status == "SKIP")
    summary = {"passed": passed, "failed": failed, "skipped": skipped, "total": len(runner.results)}
    if args.json:
        print(json.dumps({"summary": summary, "results": [r.__dict__ for r in runner.results]}, indent=2))
    else:
        print(f"\nSUMMARY: {passed} passed, {failed} failed, {skipped} skipped (total {len(runner.results)})")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
