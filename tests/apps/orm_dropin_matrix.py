#!/usr/bin/env python3
"""Real-world SQLAlchemy 2.x + psycopg3 + pgvector + MCP drop-in verification suite.

Exercises a live `pgarbor serve` instance end-to-end across:
  1. SQLAlchemy 2.x ORM & Core:
     - Declarative models (`DeclarativeBase`, `Mapped`, `mapped_column`), relationships/joins,
       foreign keys with `ON DELETE CASCADE`
     - `sa.inspect(engine)`: `get_schema_names`, `get_table_names`, `get_view_names`,
       `get_columns`, `get_pk_constraint`, `get_foreign_keys`, `get_indexes`,
       `get_unique_constraints`, `get_check_constraints`
     - PostgreSQL types: native `sa.Enum`, `JSONB`, `UUID`, `NUMERIC`, `ARRAY(Text)`,
       `DateTime(timezone=True)`
     - Nested savepoints (`session.begin_nested()` commit & rollback)
     - Bulk insert + `RETURNING`, `UPDATE`, `DELETE` (Core & ORM)
     - CTEs and window functions (`row_number()`, `sum() OVER (...)`)
     - Migrations-style `ALTER TABLE` (add column, alter nullability, add constraint,
       create index, drop column)
  2. Official `pgvector` Python package (`pgvector.psycopg.register_vector` and
     `pgvector.sqlalchemy`):
     - Numpy-free `Vector`, `HalfVector`, `SparseVector` roundtrip
     - Binary wire format (`binary=True`) roundtrip
     - `vector(3)` typmod enforcement (reject mismatched dimensions with SQLSTATE `22000`)
     - HNSW index `l2_distance`, `cosine_distance`, `max_inner_product`, and filtered
       `SET hnsw.iterative_scan = relaxed_order` query
  3. Built-in `pgarbor mcp` stdio JSON-RPC 2.0 server (when `--pgarbor-bin` is given):
     - `initialize`, `notifications/initialized`, `ping`, `tools/list` (all 7 tools)
     - `tools/call` across `pgarbor_query`, `pgarbor_schema`, `pgarbor_explain`,
       `pgarbor_branch_list`, `pgarbor_branch_create`, `pgarbor_branch_diff`,
       `pgarbor_branch_reset`

Example:
  uv run --no-project --with 'sqlalchemy>=2' --with 'psycopg[binary]' --with 'pgvector' \\
    python3 tests/apps/orm_dropin_matrix.py --pgarbor-bin ./target/release/pgarbor
"""

from __future__ import annotations

import argparse
import datetime
import decimal
import enum
import importlib.metadata
import json
import math
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Optional

import psycopg
import sqlalchemy as sa
from psycopg.errors import DataError
from sqlalchemy import (
    CheckConstraint,
    DateTime,
    ForeignKey,
    Index,
    Integer,
    Numeric,
    String,
    Text,
    UniqueConstraint,
    delete,
    func,
    inspect,
    select,
    text,
    update,
)
from sqlalchemy.dialects.postgresql import ARRAY, JSONB, UUID as PG_UUID
from sqlalchemy.orm import DeclarativeBase, Mapped, Session, joinedload, mapped_column, relationship

try:
    from pgvector import HalfVector, SparseVector, Vector
    from pgvector.psycopg import register_vector
    from pgvector.sqlalchemy import HALFVEC, SPARSEVEC, VECTOR

    HAVE_PGVECTOR = True
except ImportError:
    HAVE_PGVECTOR = False


TEST_SCHEMA = "orm_dropin"


@dataclass
class CheckResult:
    category: str
    name: str
    status: str  # PASS | FAIL | SKIP
    detail: str = ""


@dataclass
class Runner:
    results: list[CheckResult] = field(default_factory=list)

    def run(self, category: str, name: str, fn: Callable[[], str | None]) -> None:
        try:
            detail = fn() or ""
            self.results.append(CheckResult(category=category, name=name, status="PASS", detail=detail))
            suffix = f" ({detail})" if detail else ""
            print(f"PASS [{category}] {name}{suffix}", flush=True)
        except SkipCheck as exc:
            self.results.append(CheckResult(category=category, name=name, status="SKIP", detail=str(exc)))
            print(f"SKIP [{category}] {name} ({exc})", flush=True)
        except Exception as exc:
            msg = f"{type(exc).__name__}: {exc}"
            self.results.append(CheckResult(category=category, name=name, status="FAIL", detail=msg))
            print(f"FAIL [{category}] {name}: {msg}", flush=True)


class SkipCheck(Exception):
    pass


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_for_server(dsn: str, timeout: float = 20.0) -> None:
    deadline = time.monotonic() + timeout
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            with psycopg.connect(dsn, connect_timeout=2) as conn:
                with conn.cursor() as cur:
                    cur.execute("SELECT 1")
                    cur.fetchone()
                    return
        except Exception as exc:
            last_err = exc
            time.sleep(0.1)
    raise RuntimeError(f"pgarbor serve did not become ready at {dsn}: {last_err}")


class OrderStatus(enum.Enum):
    PENDING = "pending"
    PAID = "paid"
    CANCELLED = "cancelled"


class Base(DeclarativeBase):
    metadata = sa.MetaData(schema=TEST_SCHEMA)


class Customer(Base):
    __tablename__ = "customers"
    __table_args__ = (
        UniqueConstraint("email", name="uq_customers_email"),
        CheckConstraint("char_length(name) > 0", name="ck_customers_name_nonempty"),
        Index("ix_customers_tags", "tags", postgresql_using="gin"),
    )

    id: Mapped[uuid.UUID] = mapped_column(PG_UUID(as_uuid=True), primary_key=True, default=uuid.uuid4)
    email: Mapped[str] = mapped_column(String(200), nullable=False)
    name: Mapped[str] = mapped_column(Text, nullable=False)
    tags: Mapped[list[str]] = mapped_column(ARRAY(Text), nullable=False, server_default=text("'{}'::text[]"))
    profile: Mapped[dict[str, Any]] = mapped_column(JSONB, nullable=False, server_default=text("'{}'::jsonb"))
    created_at: Mapped[datetime.datetime] = mapped_column(
        DateTime(timezone=True), nullable=False, server_default=func.now()
    )

    orders: Mapped[list["Order"]] = relationship(
        back_populates="customer", cascade="all, delete-orphan", order_by="Order.seq"
    )


class Order(Base):
    __tablename__ = "orders"
    __table_args__ = (
        CheckConstraint("amount >= 0", name="ck_orders_amount_nonneg"),
        Index("ix_orders_customer_status", "customer_id", "status"),
    )

    id: Mapped[int] = mapped_column(Integer, primary_key=True, autoincrement=True)
    seq: Mapped[int] = mapped_column(Integer, nullable=False)
    customer_id: Mapped[uuid.UUID] = mapped_column(
        PG_UUID(as_uuid=True), ForeignKey(f"{TEST_SCHEMA}.customers.id", ondelete="CASCADE"), nullable=False
    )
    status: Mapped[OrderStatus] = mapped_column(
        sa.Enum(OrderStatus, name="order_status", schema=TEST_SCHEMA, values_callable=lambda e: [m.value for m in e]),
        nullable=False,
    )
    amount: Mapped[decimal.Decimal] = mapped_column(Numeric(12, 2), nullable=False)
    meta: Mapped[dict[str, Any]] = mapped_column(JSONB, nullable=False, server_default=text("'{}'::jsonb"))
    placed_at: Mapped[datetime.datetime] = mapped_column(DateTime(timezone=True), nullable=False)

    customer: Mapped[Customer] = relationship(back_populates="orders")


class EmbeddingItem(Base):
    __tablename__ = "embeddings"

    id: Mapped[int] = mapped_column(Integer, primary_key=True, autoincrement=True)
    category: Mapped[str] = mapped_column(Text, nullable=False)
    label: Mapped[str] = mapped_column(Text, nullable=False)
    emb: Mapped[Any] = mapped_column(VECTOR(3), nullable=False) if HAVE_PGVECTOR else mapped_column(Text, nullable=False)
    hemb: Mapped[Optional[Any]] = (
        mapped_column(HALFVEC(3), nullable=True) if HAVE_PGVECTOR else mapped_column(Text, nullable=True)
    )
    semb: Mapped[Optional[Any]] = (
        mapped_column(SPARSEVEC(4), nullable=True) if HAVE_PGVECTOR else mapped_column(Text, nullable=True)
    )


def approx(a: float, b: float, tol: float = 1e-3) -> bool:
    return math.isfinite(a) and abs(a - b) <= tol


def run_suite(dsn: str, pgarbor_bin: str | None, db_path: str | None, runner: Runner) -> None:
    sa_url = dsn.replace("postgresql://", "postgresql+psycopg://", 1)
    engine = sa.create_engine(sa_url, future=True)

    with engine.begin() as conn:
        conn.execute(text("CREATE EXTENSION IF NOT EXISTS vector"))
        conn.execute(text(f"DROP SCHEMA IF EXISTS {TEST_SCHEMA} CASCADE"))
        conn.execute(text(f"CREATE SCHEMA {TEST_SCHEMA}"))

    # ------------------------------------------------------------------
    # 1. SQLAlchemy 2.x ORM & Core
    # ------------------------------------------------------------------
    def check_ddl_and_create_all() -> str:
        Base.metadata.create_all(engine, tables=[Customer.__table__, Order.__table__])
        with engine.begin() as conn:
            conn.execute(
                text(
                    f"CREATE VIEW {TEST_SCHEMA}.paid_order_totals AS "
                    f"SELECT c.id AS customer_id, c.email, SUM(o.amount) AS total_paid "
                    f"FROM {TEST_SCHEMA}.customers c "
                    f"JOIN {TEST_SCHEMA}.orders o ON o.customer_id = c.id "
                    f"WHERE o.status = 'paid' "
                    f"GROUP BY c.id, c.email"
                )
            )
        return "tables + enum + gin/btree indexes + view created"

    runner.run("sqlalchemy", "declarative_create_all_and_view", check_ddl_and_create_all)

    def check_orm_insert_relationships_types() -> str:
        t0 = datetime.datetime(2026, 12, 1, 10, 30, 0, tzinfo=datetime.timezone.utc)
        t1 = datetime.datetime(2026, 12, 2, 14, 15, 0, tzinfo=datetime.timezone.utc)
        alice_id = uuid.UUID("11111111-2222-3333-4444-555555555555")
        bob_id = uuid.UUID("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
        with Session(engine) as session:
            alice = Customer(
                id=alice_id,
                email="alice@example.com",
                name="Alice",
                tags=["vip", "beta"],
                profile={"tier": "gold", "flags": {"newsletter": True}},
                created_at=t0,
                orders=[
                    Order(seq=1, status=OrderStatus.PAID, amount=decimal.Decimal("42.50"), meta={"sku": "A1"}, placed_at=t0),
                    Order(seq=2, status=OrderStatus.PAID, amount=decimal.Decimal("17.25"), meta={"sku": "A2"}, placed_at=t1),
                    Order(seq=3, status=OrderStatus.PENDING, amount=decimal.Decimal("99.00"), meta={"sku": "A3"}, placed_at=t1),
                ],
            )
            bob = Customer(
                id=bob_id,
                email="bob@example.com",
                name="Bob",
                tags=["standard"],
                profile={"tier": "silver"},
                created_at=t1,
                orders=[
                    Order(seq=1, status=OrderStatus.CANCELLED, amount=decimal.Decimal("10.00"), meta={"sku": "B1"}, placed_at=t1),
                ],
            )
            session.add_all([alice, bob])
            session.commit()

        with Session(engine) as session:
            loaded = (
                session.execute(
                    select(Customer).options(joinedload(Customer.orders)).order_by(Customer.email)
                )
                .unique()
                .scalars()
                .all()
            )
            assert [c.email for c in loaded] == ["alice@example.com", "bob@example.com"]
            a, b = loaded
            assert a.id == alice_id
            assert a.tags == ["vip", "beta"]
            assert a.profile["flags"]["newsletter"] is True
            assert a.created_at.utcoffset() == datetime.timedelta(0)
            assert a.created_at == t0
            assert [o.status for o in a.orders] == [OrderStatus.PAID, OrderStatus.PAID, OrderStatus.PENDING]
            assert [o.amount for o in a.orders] == [
                decimal.Decimal("42.50"),
                decimal.Decimal("17.25"),
                decimal.Decimal("99.00"),
            ]
            assert b.orders[0].status == OrderStatus.CANCELLED
        return "2 customers, 4 orders, Enum/JSONB/UUID/NUMERIC/ARRAY/timestamptz"

    runner.run("sqlalchemy", "orm_relationships_and_pg_types", check_orm_insert_relationships_types)

    def check_view_query_and_join() -> str:
        with engine.connect() as conn:
            rows = conn.execute(
                text(f"SELECT email, total_paid FROM {TEST_SCHEMA}.paid_order_totals ORDER BY email")
            ).all()
            assert rows == [("alice@example.com", decimal.Decimal("59.75"))], rows
        return "paid_order_totals = 59.75"

    runner.run("sqlalchemy", "view_aggregation_query", check_view_query_and_join)

    def check_inspect_schema_and_objects() -> str:
        insp = inspect(engine)
        schemas = insp.get_schema_names()
        assert TEST_SCHEMA in schemas, f"missing {TEST_SCHEMA} in {schemas}"

        tables = sorted(insp.get_table_names(schema=TEST_SCHEMA))
        assert tables == ["customers", "orders"], tables

        views = insp.get_view_names(schema=TEST_SCHEMA)
        assert views == ["paid_order_totals"], views

        cust_cols = {c["name"]: c for c in insp.get_columns("customers", schema=TEST_SCHEMA)}
        assert set(cust_cols.keys()) == {"id", "email", "name", "tags", "profile", "created_at"}, set(cust_cols)
        assert cust_cols["email"]["nullable"] is False
        assert isinstance(cust_cols["profile"]["type"], JSONB), repr(cust_cols["profile"]["type"])
        assert isinstance(cust_cols["tags"]["type"], ARRAY), repr(cust_cols["tags"]["type"])

        ord_cols = {c["name"]: c for c in insp.get_columns("orders", schema=TEST_SCHEMA)}
        assert isinstance(ord_cols["amount"]["type"], sa.Numeric), repr(ord_cols["amount"]["type"])
        assert ord_cols["status"]["type"].name == "order_status", repr(ord_cols["status"]["type"])

        pk = insp.get_pk_constraint("customers", schema=TEST_SCHEMA)
        assert pk["constrained_columns"] == ["id"], pk

        fks = insp.get_foreign_keys("orders", schema=TEST_SCHEMA)
        assert len(fks) == 1, fks
        assert fks[0]["constrained_columns"] == ["customer_id"], fks[0]
        assert fks[0]["referred_table"] == "customers", fks[0]
        assert fks[0]["referred_columns"] == ["id"], fks[0]
        assert fks[0]["options"].get("ondelete") == "CASCADE", fks[0]

        indexes = {ix["name"]: ix for ix in insp.get_indexes("customers", schema=TEST_SCHEMA)}
        assert "ix_customers_tags" in indexes, indexes
        ord_indexes = {ix["name"]: ix for ix in insp.get_indexes("orders", schema=TEST_SCHEMA)}
        assert "ix_orders_customer_status" in ord_indexes, ord_indexes

        uqs = insp.get_unique_constraints("customers", schema=TEST_SCHEMA)
        assert any(u["name"] == "uq_customers_email" and u["column_names"] == ["email"] for u in uqs), uqs

        cks = insp.get_check_constraints("orders", schema=TEST_SCHEMA)
        assert any(c["name"] == "ck_orders_amount_nonneg" for c in cks), cks
        cust_cks = insp.get_check_constraints("customers", schema=TEST_SCHEMA)
        assert any(c["name"] == "ck_customers_name_nonempty" for c in cust_cks), cust_cks

        enums = insp.get_enums(schema=TEST_SCHEMA)
        assert any(e["name"] == "order_status" and e["labels"] == ["pending", "paid", "cancelled"] for e in enums), enums

        seqs = insp.get_sequence_names(schema=TEST_SCHEMA)
        assert "orders_id_seq" in seqs, seqs

        vdef = insp.get_view_definition("paid_order_totals", schema=TEST_SCHEMA)
        assert vdef and "paid" in vdef, vdef

        reflected = sa.MetaData()
        reflected.reflect(bind=engine, schema=TEST_SCHEMA, only=["customers", "orders", "paid_order_totals"], views=True)
        assert {
            f"{TEST_SCHEMA}.customers",
            f"{TEST_SCHEMA}.orders",
            f"{TEST_SCHEMA}.paid_order_totals",
        }.issubset(set(reflected.tables.keys())), sorted(reflected.tables.keys())

        return (
            f"schemas={len(schemas)} tables={len(tables)} views={len(views)} "
            f"enums={len(enums)} seqs={len(seqs)} fks={len(fks)} uqs={len(uqs)} cks={len(cks) + len(cust_cks)}"
        )

    runner.run("sqlalchemy", "inspect_engine_full_matrix", check_inspect_schema_and_objects)

    def check_savepoints_nested() -> str:
        with Session(engine) as session:
            tmp_id = uuid.UUID("99999999-8888-7777-6666-555555555555")
            session.add(Customer(id=tmp_id, email="sp_outer@example.com", name="Outer", tags=[], profile={}))
            session.flush()

            with session.begin_nested():
                session.add(
                    Customer(
                        id=uuid.UUID("99999999-8888-7777-6666-555555555556"),
                        email="sp_keep@example.com",
                        name="Keep",
                        tags=["ok"],
                        profile={},
                    )
                )

            try:
                with session.begin_nested():
                    session.add(
                        Customer(
                            id=uuid.UUID("99999999-8888-7777-6666-555555555557"),
                            email="sp_rollback@example.com",
                            name="Rollback",
                            tags=[],
                            profile={},
                        )
                    )
                    session.flush()
                    raise RuntimeError("force nested rollback")
            except RuntimeError:
                pass

            session.commit()

        with Session(engine) as session:
            emails = session.execute(
                select(Customer.email).where(Customer.email.like("sp_%")).order_by(Customer.email)
            ).scalars().all()
            assert emails == ["sp_keep@example.com", "sp_outer@example.com"], emails
            session.execute(delete(Customer).where(Customer.email.like("sp_%")))
            session.commit()
        return "nested commit kept, nested rollback discarded"

    runner.run("sqlalchemy", "session_begin_nested_savepoints", check_savepoints_nested)

    def check_bulk_insert_returning_update_delete() -> str:
        alice_id = uuid.UUID("11111111-2222-3333-4444-555555555555")
        t = datetime.datetime(2026, 12, 3, 12, 0, 0, tzinfo=datetime.timezone.utc)
        rows = [
            {
                "seq": 10 + i,
                "customer_id": alice_id,
                "status": OrderStatus.PENDING,
                "amount": decimal.Decimal(f"{i + 1}.00"),
                "meta": {"batch": True, "idx": i},
                "placed_at": t,
            }
            for i in range(5)
        ]
        with engine.begin() as conn:
            inserted = conn.execute(
                sa.insert(Order).returning(Order.id, Order.seq, Order.amount),
                rows,
            ).all()
            assert len(inserted) == 5, inserted
            ids = [r[0] for r in inserted]
            assert [r[1] for r in inserted] == [10, 11, 12, 13, 14], inserted

            updated = conn.execute(
                update(Order)
                .where(Order.id.in_(ids), Order.seq >= 13)
                .values(status=OrderStatus.PAID)
                .returning(Order.seq, Order.status)
            ).all()
            assert sorted(updated) == [(13, OrderStatus.PAID), (14, OrderStatus.PAID)], updated

            deleted = conn.execute(
                delete(Order).where(Order.id.in_(ids)).returning(Order.id)
            ).all()
            assert len(deleted) == 5, deleted
        return "bulk insert RETURNING 5, UPDATE RETURNING 2, DELETE RETURNING 5"

    runner.run("sqlalchemy", "bulk_insert_returning_update_delete", check_bulk_insert_returning_update_delete)

    def check_cte_and_window_functions() -> str:
        with Session(engine) as session:
            ranked_cte = (
                select(
                    Customer.email.label("email"),
                    Order.seq.label("seq"),
                    Order.amount.label("amount"),
                    func.row_number()
                    .over(partition_by=Customer.id, order_by=Order.seq)
                    .label("rn"),
                    func.sum(Order.amount)
                    .over(partition_by=Customer.id, order_by=Order.seq)
                    .label("running_total"),
                )
                .join(Order, Order.customer_id == Customer.id)
                .cte("ranked_orders")
            )
            stmt = (
                select(
                    ranked_cte.c.email,
                    ranked_cte.c.seq,
                    ranked_cte.c.rn,
                    ranked_cte.c.running_total,
                )
                .where(ranked_cte.c.email == "alice@example.com")
                .order_by(ranked_cte.c.seq)
            )
            res = session.execute(stmt).all()
            expected = [
                ("alice@example.com", 1, 1, decimal.Decimal("42.50")),
                ("alice@example.com", 2, 2, decimal.Decimal("59.75")),
                ("alice@example.com", 3, 3, decimal.Decimal("158.75")),
            ]
            assert res == expected, f"got {res}"
        return "CTE + row_number() + running sum()"

    runner.run("sqlalchemy", "cte_and_window_functions", check_cte_and_window_functions)

    def check_fk_cascade_delete() -> str:
        cid = uuid.UUID("77777777-6666-5555-4444-333333333333")
        t = datetime.datetime(2026, 12, 4, 0, 0, 0, tzinfo=datetime.timezone.utc)
        with Session(engine) as session:
            session.add(
                Customer(
                    id=cid,
                    email="cascade@example.com",
                    name="Cascade",
                    tags=[],
                    profile={},
                    orders=[Order(seq=1, status=OrderStatus.PENDING, amount=decimal.Decimal("5.00"), meta={}, placed_at=t)],
                )
            )
            session.commit()
        with engine.begin() as conn:
            conn.execute(text(f"DELETE FROM {TEST_SCHEMA}.customers WHERE id = :id"), {"id": cid})
            left = conn.execute(
                text(f"SELECT count(*) FROM {TEST_SCHEMA}.orders WHERE customer_id = :id"), {"id": cid}
            ).scalar_one()
            assert left == 0, left
        return "ON DELETE CASCADE cleared child order"

    runner.run("sqlalchemy", "foreign_key_on_delete_cascade", check_fk_cascade_delete)

    def check_migration_style_alter_table() -> str:
        with engine.begin() as conn:
            conn.execute(text(f"ALTER TABLE {TEST_SCHEMA}.customers ADD COLUMN score numeric(6,2)"))
            conn.execute(text(f"UPDATE {TEST_SCHEMA}.customers SET score = 10.50"))
            conn.execute(text(f"ALTER TABLE {TEST_SCHEMA}.customers ALTER COLUMN score SET NOT NULL"))
            conn.execute(
                text(f"ALTER TABLE {TEST_SCHEMA}.customers ADD CONSTRAINT ck_customers_score CHECK (score >= 0)")
            )
            conn.execute(text(f"CREATE INDEX ix_customers_score ON {TEST_SCHEMA}.customers (score)"))

        insp = inspect(engine)
        cols = {c["name"]: c for c in insp.get_columns("customers", schema=TEST_SCHEMA)}
        assert "score" in cols and cols["score"]["nullable"] is False, cols.get("score")
        cks = insp.get_check_constraints("customers", schema=TEST_SCHEMA)
        assert any(c["name"] == "ck_customers_score" for c in cks), cks
        ixes = {i["name"] for i in insp.get_indexes("customers", schema=TEST_SCHEMA)}
        assert "ix_customers_score" in ixes, ixes

        with engine.begin() as conn:
            conn.execute(text(f"ALTER TABLE {TEST_SCHEMA}.customers DROP COLUMN score"))

        cols_after = {c["name"] for c in inspect(engine).get_columns("customers", schema=TEST_SCHEMA)}
        assert "score" not in cols_after, cols_after
        return "ADD COLUMN / SET NOT NULL / ADD CHECK / CREATE INDEX / DROP COLUMN"

    runner.run("sqlalchemy", "migrations_alter_table_lifecycle", check_migration_style_alter_table)

    # ------------------------------------------------------------------
    # 2. Official `pgvector` Python package + psycopg3 binary wire
    # ------------------------------------------------------------------
    def check_pgvector_types_and_binary_wire() -> str:
        if not HAVE_PGVECTOR:
            raise SkipCheck("pgvector package not installed")
        ver = importlib.metadata.version("pgvector")
        Base.metadata.create_all(engine, tables=[EmbeddingItem.__table__])

        with psycopg.connect(dsn, autocommit=True) as conn:
            register_vector(conn)
            with conn.cursor() as cur:
                cur.execute(
                    f"INSERT INTO {TEST_SCHEMA}.embeddings (category, label, emb, hemb, semb) "
                    f"VALUES (%s, %s, %s, %s, %s)",
                    (
                        "tech",
                        "origin",
                        Vector([1.0, 0.0, 0.0]),
                        HalfVector([1.0, 0.5, 0.0]),
                        SparseVector({0: 1.0, 3: 2.5}, 4),
                    ),
                )
                # Binary wire format roundtrip (execute with binary=True).
                cur.execute(
                    f"SELECT emb, hemb, semb FROM {TEST_SCHEMA}.embeddings WHERE label = %s",
                    ("origin",),
                    binary=True,
                )
                emb, hemb, semb = cur.fetchone()
                assert isinstance(emb, Vector), f"expected Vector, got {type(emb)}"
                assert isinstance(hemb, HalfVector), f"expected HalfVector, got {type(hemb)}"
                assert isinstance(semb, SparseVector), f"expected SparseVector, got {type(semb)}"
                assert emb.to_list() == [1.0, 0.0, 0.0], emb
                assert hemb.to_list() == [1.0, 0.5, 0.0], hemb
                assert semb.dimensions() == 4, semb.dimensions()
                assert semb.to_list() == [1.0, 0.0, 0.0, 2.5], semb.to_list()

                # Text wire format roundtrip check too.
                cur.execute(
                    f"SELECT emb, hemb, semb FROM {TEST_SCHEMA}.embeddings WHERE label = %s",
                    ("origin",),
                    binary=False,
                )
                emb_t, hemb_t, semb_t = cur.fetchone()
                assert emb_t.to_list() == [1.0, 0.0, 0.0]
                assert hemb_t.to_list() == [1.0, 0.5, 0.0]
                assert semb_t.to_list() == [1.0, 0.0, 0.0, 2.5]
        return f"pgvector {ver} Vector/HalfVector/SparseVector binary+text roundtrip"

    runner.run("pgvector", "numpy_free_types_and_binary_wire", check_pgvector_types_and_binary_wire)

    def check_pgvector_typmod_enforcement() -> str:
        if not HAVE_PGVECTOR:
            raise SkipCheck("pgvector package not installed")
        with psycopg.connect(dsn, autocommit=True) as conn:
            register_vector(conn)
            with conn.cursor() as cur:
                cur.execute(
                    f"SELECT format_type(a.atttypid, a.atttypmod) "
                    f"FROM pg_attribute a "
                    f"JOIN pg_class c ON c.oid = a.attrelid "
                    f"JOIN pg_namespace n ON n.oid = c.relnamespace "
                    f"WHERE n.nspname = %s AND c.relname = 'embeddings' AND a.attname = 'emb'",
                    (TEST_SCHEMA,),
                )
                fmt = cur.fetchone()[0]
                assert fmt == "vector(3)", f"expected vector(3), got {fmt!r}"

                caught = None
                try:
                    cur.execute(
                        f"INSERT INTO {TEST_SCHEMA}.embeddings (category, label, emb) VALUES (%s, %s, %s)",
                        ("bad", "wrong-dim", Vector([1.0, 2.0])),
                    )
                except DataError as exc:
                    caught = exc
                assert caught is not None, "expected SQLSTATE 22000 DataError for vector(2) into vector(3)"
                assert caught.sqlstate == "22000", f"expected 22000, got {caught.sqlstate}: {caught}"
        return "format_type=vector(3), wrong dim rejected with 22000"

    runner.run("pgvector", "vector_typmod_enforcement", check_pgvector_typmod_enforcement)

    def check_pgvector_hnsw_distance_ops_and_iterative_scan() -> str:
        if not HAVE_PGVECTOR:
            raise SkipCheck("pgvector package not installed")
        with psycopg.connect(dsn, autocommit=True) as conn:
            register_vector(conn)
            with conn.cursor() as cur:
                cur.execute(f"DELETE FROM {TEST_SCHEMA}.embeddings")
                # Spread embeddings around the sphere so HNSW graphs stay connected.
                # Note: orthogonal clusters with naive closest-k pruning can disconnect
                # under vector_cosine_ops (tracked outside this suite in vector_index.rs).
                for i in range(40):
                    cat = "target" if i % 8 == 0 else "noise"
                    angle = (i * math.pi) / 20.0
                    if i == 0:
                        vec = Vector([0.0, 0.0, 1.0])
                    elif i == 39:
                        vec = Vector([10.0, 0.0, 1.0])
                    else:
                        vec = Vector([
                            round(math.cos(angle), 4),
                            round(math.sin(angle), 4),
                            0.9 if cat == "target" else 0.15,
                        ])
                    cur.execute(
                        f"INSERT INTO {TEST_SCHEMA}.embeddings (category, label, emb) VALUES (%s, %s, %s)",
                        (cat, f"item-{i}", vec),
                    )
                cur.execute(
                    f"CREATE INDEX ix_emb_hnsw_l2 ON {TEST_SCHEMA}.embeddings "
                    f"USING hnsw (emb vector_l2_ops) WITH (m = 8, ef_construction = 32)"
                )
                cur.execute(
                    f"CREATE INDEX ix_emb_hnsw_cos ON {TEST_SCHEMA}.embeddings "
                    f"USING hnsw (emb vector_cosine_ops) WITH (m = 8, ef_construction = 32)"
                )
                cur.execute(
                    f"CREATE INDEX ix_emb_hnsw_ip ON {TEST_SCHEMA}.embeddings "
                    f"USING hnsw (emb vector_ip_ops) WITH (m = 8, ef_construction = 32)"
                )

                # Explicit distance ops check.
                q = Vector([0.0, 0.0, 1.0])
                cur.execute(
                    f"SELECT label, emb <-> %s AS l2, emb <=> %s AS cos, emb <#> %s AS neg_ip "
                    f"FROM {TEST_SCHEMA}.embeddings WHERE label = 'item-0'",
                    (q, q, q),
                )
                label, l2, cos, neg_ip = cur.fetchone()
                assert label == "item-0"
                assert approx(float(l2), 0.0), l2
                assert approx(float(cos), 0.0), cos
                assert approx(float(neg_ip), -1.0), neg_ip

                # Filtered HNSW search with hnsw.iterative_scan = relaxed_order.
                cur.execute("SET hnsw.iterative_scan = relaxed_order")
                cur.execute(
                    f"SELECT label, category FROM {TEST_SCHEMA}.embeddings "
                    f"WHERE category = 'target' ORDER BY emb <-> %s LIMIT 5",
                    (q,),
                )
                rows = cur.fetchall()
                assert len(rows) == 5, f"expected 5 target rows with iterative_scan, got {rows}"
                assert all(r[1] == "target" for r in rows), rows
                assert rows[0][0] == "item-0", rows

        # Also exercise SQLAlchemy pgvector comparator methods.
        with Session(engine) as session:
            q = Vector([0.0, 0.0, 1.0])
            top_l2 = session.execute(
                select(EmbeddingItem.label)
                .order_by(EmbeddingItem.emb.l2_distance(q))
                .limit(1)
            ).scalar_one()
            top_cos = session.execute(
                select(EmbeddingItem.label)
                .order_by(EmbeddingItem.emb.cosine_distance(q))
                .limit(1)
            ).scalar_one()
            top_ip = session.execute(
                select(EmbeddingItem.label)
                .order_by(EmbeddingItem.emb.max_inner_product(Vector([100.0, 0.0, 10.0])))
                .limit(1)
            ).scalar_one()
            assert top_l2 == "item-0", top_l2
            assert top_cos == "item-0", top_cos
            assert top_ip == "item-39", top_ip
        return "HNSW l2/cosine/ip + iterative_scan=relaxed_order + SA comparators"

    runner.run("pgvector", "hnsw_distances_and_iterative_scan", check_pgvector_hnsw_distance_ops_and_iterative_scan)

    engine.dispose()

    # ------------------------------------------------------------------
    # 3. Built-in `pgarbor mcp` stdio JSON-RPC 2.0 server
    # ------------------------------------------------------------------
    def check_mcp_stdio_all_7_tools() -> str:
        if not pgarbor_bin or not db_path:
            raise SkipCheck("--pgarbor-bin and temp db required for MCP check")
        # Stop serving isn't needed if we open a fresh temp DB for MCP, avoiding lock contention.
        with tempfile.TemporaryDirectory(prefix="pgarbor_mcp_") as mcp_dir:
            mcp_db = str(Path(mcp_dir) / "mcp.pga")
            proc = subprocess.Popen(
                [pgarbor_bin, "mcp", mcp_db, "--create"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                bufsize=1,
            )
            try:
                assert proc.stdin is not None and proc.stdout is not None

                def send(msg: dict[str, Any]) -> dict[str, Any] | None:
                    proc.stdin.write(json.dumps(msg) + "\n")
                    proc.stdin.flush()
                    if "id" not in msg:
                        return None
                    line = proc.stdout.readline()
                    assert line, f"MCP EOF (stderr={proc.stderr.read() if proc.stderr else ''})"
                    return json.loads(line)

                init = send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}})
                assert init and init["result"]["serverInfo"]["name"] == "pgarbor-mcp", init
                send({"jsonrpc": "2.0", "method": "notifications/initialized"})

                pong = send({"jsonrpc": "2.0", "id": 2, "method": "ping"})
                assert pong and pong["result"] == {}, pong

                listed = send({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}})
                tool_names = [t["name"] for t in listed["result"]["tools"]]
                expected_tools = [
                    "pgarbor_query",
                    "pgarbor_schema",
                    "pgarbor_explain",
                    "pgarbor_branch_list",
                    "pgarbor_branch_create",
                    "pgarbor_branch_diff",
                    "pgarbor_branch_reset",
                    "pgarbor_vector_search",
                    "pgarbor_branch_ephemeral_query",
                    "pgarbor_migration_dry_run",
                    "pgarbor_branch_undo",
                    "pgarbor_branch_delete",
                    "pgarbor_branch_status",
                ]
                assert set(expected_tools).issubset(set(tool_names)), tool_names

                def call_tool(req_id: int, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
                    resp = send(
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "method": "tools/call",
                            "params": {"name": name, "arguments": arguments},
                        }
                    )
                    assert resp is not None, name
                    res = resp["result"]
                    assert res["isError"] is False, f"{name} returned error: {res}"
                    return json.loads(res["content"][0]["text"])

                refused = send(
                    {
                        "jsonrpc": "2.0",
                        "id": 40,
                        "method": "tools/call",
                        "params": {"name": "pgarbor_query", "arguments": {"sql": "CREATE TABLE items_blocked (id int)"}},
                    }
                )
                assert refused is not None and refused["result"]["isError"] is True, refused
                assert "protected" in refused["result"]["content"][0]["text"], refused

                q_ddl = call_tool(4, "pgarbor_query", {"confirm_protected": True, "sql": "CREATE TABLE items (id int PRIMARY KEY, name text); INSERT INTO items VALUES (1, 'a'), (2, 'b')"})
                assert q_ddl["tag"] in ("INSERT 0 2", "INSERT 2"), q_ddl

                q_sel = call_tool(5, "pgarbor_query", {"sql": "SELECT id, name FROM items ORDER BY id"})
                assert q_sel["row_count"] == 2 and q_sel["rows"] == [[1, "a"], [2, "b"]], q_sel

                schema = call_tool(6, "pgarbor_schema", {"schema": "public"})
                assert any(t.get("name") == "items" or t.get("table") == "items" for t in schema.get("tables", [])), schema

                exp = call_tool(7, "pgarbor_explain", {"sql": "SELECT * FROM items WHERE id = 1", "analyze": True})
                assert exp, exp

                bl = call_tool(8, "pgarbor_branch_list", {})
                assert len(bl["branches"]) >= 1, bl
                main_branch = bl["branches"][0]["name"]

                bc = call_tool(9, "pgarbor_branch_create", {"name": "feat", "from": main_branch})
                assert bc["name"] == "feat" or bc.get("branch") == "feat", bc

                call_tool(10, "pgarbor_query", {"branch": "feat", "sql": "ALTER TABLE items ADD COLUMN note text"})
                diff = call_tool(11, "pgarbor_branch_diff", {"from": main_branch, "to": "feat"})
                assert "note" in json.dumps(diff), diff

                reset = call_tool(12, "pgarbor_branch_reset", {"name": "feat", "to": main_branch})
                assert reset, reset
                diff_after = call_tool(13, "pgarbor_branch_diff", {"from": main_branch, "to": "feat"})
                assert "note" not in json.dumps(diff_after), diff_after
                eph = call_tool(
                    14,
                    "pgarbor_branch_ephemeral_query",
                    {"sql": "CREATE TABLE scratch_ok(x int); INSERT INTO scratch_ok VALUES (7); SELECT x FROM scratch_ok"},
                )
                assert eph, eph
                bl_after = call_tool(15, "pgarbor_branch_list", {})
                assert len(bl_after["branches"]) == len(bl["branches"]) + 1, bl_after
            finally:
                if proc.stdin:
                    proc.stdin.close()
                proc.wait(timeout=5)
        return f"{len(tool_names)} MCP tools listed & core tools verified over stdio JSON-RPC 2.0"

    runner.run("mcp", "stdio_jsonrpc_all_tools", check_mcp_stdio_all_7_tools)


def main() -> int:
    parser = argparse.ArgumentParser(description="SQLAlchemy 2.x + psycopg3 + pgvector + MCP drop-in matrix")
    parser.add_argument("--pgarbor-dsn", help="Existing live PGArbor DSN (otherwise launches temporary pgarbor serve)")
    parser.add_argument("--pgarbor-bin", help="Path to pgarbor binary (for auto-launch and MCP check)")
    args = parser.parse_args()

    pgarbor_bin = args.pgarbor_bin
    if not pgarbor_bin:
        candidate = Path("target/release/pgarbor")
        if candidate.is_file():
            pgarbor_bin = str(candidate.resolve())
        else:
            pgarbor_bin = shutil.which("pgarbor")

    runner = Runner()
    proc: subprocess.Popen[str] | None = None
    tmpdir: tempfile.TemporaryDirectory[str] | None = None
    db_path: str | None = None
    dsn = args.pgarbor_dsn

    try:
        if not dsn:
            if not pgarbor_bin:
                print("error: supply --pgarbor-dsn or --pgarbor-bin", file=sys.stderr)
                return 2
            tmpdir = tempfile.TemporaryDirectory(prefix="pgarbor_orm_matrix_")
            db_path = str(Path(tmpdir.name) / "orm.pga")
            port = pick_free_port()
            subprocess.run([pgarbor_bin, "init", db_path], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            proc = subprocess.Popen(
                [pgarbor_bin, "serve", db_path, "--host", "127.0.0.1", "--port", str(port), "--auth", "trust"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            dsn = f"postgresql://postgres@127.0.0.1:{port}/postgres"
            wait_for_server(dsn)

        print(f"SQLAlchemy {sa.__version__} | psycopg {psycopg.__version__} | "
              f"pgvector {importlib.metadata.version('pgvector') if HAVE_PGVECTOR else 'missing'}", flush=True)
        run_suite(dsn, pgarbor_bin, db_path, runner)
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        if tmpdir is not None:
            tmpdir.cleanup()

    passed = sum(1 for r in runner.results if r.status == "PASS")
    failed = sum(1 for r in runner.results if r.status == "FAIL")
    skipped = sum(1 for r in runner.results if r.status == "SKIP")
    print(f"\nSummary: {passed}/{len(runner.results)} PASS, {failed} FAIL, {skipped} SKIP", flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
