# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Copy a bounded snapshot into a fresh local development database."""

import argparse
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
from collections import Counter
from contextlib import closing
from pathlib import Path


def identifier(name):
    if not re.fullmatch(r"[a-zA-Z_][a-zA-Z_0-9]{0,62}", name):
        raise ValueError("Use simple SQL identifiers of up to 63 characters")
    return f'"{name}"'


def literal(value, kind):
    if value is None:
        return "NULL"
    if kind == "boolean" and type(value) is bool:
        return "TRUE" if value else "FALSE"
    if kind in ("bigint", "integer", "smallint") and type(value) is int:
        return str(value)
    if kind == "text" and isinstance(value, str) and "\0" not in value:
        # Keep SQL syntax and backslashes inside a distinct dollar-quoted literal.
        tag = "$pga"
        while tag in value:
            tag += "x" * len(tag)
        return tag + "$" + value + tag + "$"
    raise ValueError(f"Unexpected value type or NUL in {kind} column")


def selection(tables, flags):
    selected = {}
    for flag in flags:
        table, _, names = flag.partition("=")
        if table not in tables or table in selected:
            raise ValueError("Specify --columns once per selected table")
        columns = names.split(",")
        if len(columns) != len(set(columns)):
            raise ValueError("Duplicate column selection")
        for column in columns:
            identifier(column)
        selected[table] = set(columns)
    if selected and set(selected) != set(tables):
        raise ValueError("With --columns, list columns for every selected table")
    return selected


def project(table, fields, selected):
    if selected is None:
        return fields
    if not selected or selected - {col for col, *_ in fields}:
        raise ValueError(f"Check selected column names for {table} (case sensitive)")
    if any(key and col not in selected for col, _, _, key in fields):
        raise ValueError(f"Include every primary key column for {table} or leave the table out")
    return [field for field in fields if field[0] in selected]


def projection(fields):
    return ",".join(identifier(col) for col, *_ in fields)


def sqlite_table(db, table, selected=None):
    name = identifier(table)
    if not db.execute(
        "SELECT 1 FROM pragma_table_list WHERE schema='main' AND name=? AND type='table'",
        (table,),
    ).fetchone() or table.lower().startswith("sqlite_"):
        raise ValueError(f"Expected an ordinary table named {name} (case sensitive)")
    columns = db.execute(f"PRAGMA main.table_xinfo({name})").fetchall()
    types = {"INTEGER": "bigint", "INT": "bigint", "TEXT": "text"}
    fields = [
        (col, None if hidden else types.get(declared.upper()), required, key)
        for _, col, declared, required, _, key, hidden in columns
    ]
    fields = project(table, fields, selected)

    def read():
        yield from db.execute(f"SELECT {projection(fields)} FROM main.{name} LIMIT 1001")

    return fields, read()


def postgres_table(db, schema, table, selected=None):
    relation = identifier(schema) + "." + identifier(table)
    db.execute(f"SELECT 1 FROM ONLY {relation} LIMIT 0")
    record = db.execute(
        """
        SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
        WHERE n.nspname=%s AND c.relname=%s AND c.relkind='r'
        AND NOT c.relrowsecurity AND NOT c.relispartition
        AND NOT EXISTS (SELECT FROM pg_inherits WHERE c.oid IN (inhparent, inhrelid))
    """,
        (schema, table),
    ).fetchone()
    if not record:
        raise ValueError(f"Expected an ordinary standalone table without row security at {relation}")
    columns = db.execute(
        """
        SELECT a.attname, a.atttypid, a.attnotnull,
          COALESCE(array_position(k.conkey,a.attnum),0), a.attgenerated
        FROM pg_attribute a LEFT JOIN pg_constraint k ON k.conrelid=a.attrelid AND k.contype='p'
        WHERE a.attrelid=%s AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum
    """,
        record,
    ).fetchall()
    # Exact built-in type OIDs. A domain or extension with a similar name is not equivalent.
    types = {16: "boolean", 20: "bigint", 21: "smallint", 23: "integer", 25: "text", 1043: "text"}
    fields = [
        (col, None if generated else types.get(oid), required, key) for col, oid, required, key, generated in columns
    ]

    fields = project(table, fields, selected)

    def read():
        # Bound the response before materializing text on the client.
        lengths = [
            "coalesce(octet_length(" + identifier(col) + ")::bigint,0)" for col, kind, _, _ in fields if kind == "text"
        ]
        size = "+".join(lengths) or "0"
        count, largest, total = db.execute(
            f"SELECT count(*), max(bytes), sum(bytes) FROM "
            f"(SELECT {size} AS bytes FROM ONLY {relation} LIMIT 1001) AS sizes"
        ).fetchone()
        if count > 1000:
            raise ValueError("Limit is 1,000 rows per table")
        if largest and largest > 1048576:
            raise ValueError("Text exceeds 1 MiB per row")
        if total and total > 4194304:
            raise ValueError("Selected SQL values exceed 4 MiB")
        yield from db.execute(f"SELECT {projection(fields)} FROM ONLY {relation} LIMIT 1001")

    return fields, read()


def snapshot(tables, read, listing=False):
    remaining = 4 * 1024 * 1024
    for table in tables:
        name = identifier(table)
        columns, records = read(table)
        if listing:
            yield {
                "table": table,
                "columns": [{"name": col, "type": kind, "key": bool(key)} for col, kind, _, key in columns],
            }
            continue
        if not 1 <= len(columns) <= 32:
            raise ValueError("Expected 1–32 columns")
        definitions, keys, kinds, names = [], [], [], []
        for col, kind, required, key in columns:
            field = identifier(col)
            if not kind:
                raise ValueError(f"Unsupported type or generated column at {name}.{field}")
            kinds.append(kind)
            names.append(col)
            definitions.append(f"{field} {kind}" + (" NOT NULL" if required else ""))
            if key:
                keys.append((key, len(names) - 1))
        if keys:
            definitions.append("PRIMARY KEY (" + ",".join(identifier(names[i]) for _, i in sorted(keys)) + ")")
        sql = [f"CREATE TABLE {name} (" + ",".join(definitions) + ");"]
        rows = Counter()
        batch = []
        for index, row in enumerate(records):
            if index >= 1000:
                raise ValueError("Limit is 1,000 rows per table")
            if any(row[i] is None for _, i in keys):
                raise ValueError("PGArbor primary keys cannot contain NULL")
            values = ",".join(literal(v, k) for v, k in zip(row, kinds, strict=True))
            remaining -= len(values.encode())
            if remaining < 0:
                raise ValueError("Selected SQL values exceed 4 MiB")
            rows[row] += 1
            batch.append("(" + values + ")")
            if len(batch) == 100:
                sql.append(f"INSERT INTO {name} VALUES " + ",".join(batch) + ";")
                batch.clear()
        if batch:
            sql.append(f"INSERT INTO {name} VALUES " + ",".join(batch) + ";")
        yield name, names, rows, "".join(sql)


def postgres(service, schema, tables, selected=None, listing=False):
    import psycopg

    if not re.fullmatch(r"[a-zA-Z0-9_-]{1,63}", service):
        raise ValueError("Use a named PostgreSQL connection service")
    identifier(schema)
    if schema.startswith("pg_") or schema == "information_schema":
        raise ValueError("Choose an application schema")
    try:
        with psycopg.connect(service=service, connect_timeout=8, autocommit=True) as db, db.transaction():
            db.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            db.execute("SET LOCAL search_path = pg_catalog")
            db.execute("SET LOCAL statement_timeout = '15s'")
            db.execute("SET LOCAL lock_timeout = '3s'")
            db.execute("SET LOCAL row_security = off")
            return list(
                snapshot(tables, lambda table: postgres_table(db, schema, table, (selected or {}).get(table)), listing)
            )
    except psycopg.Error:
        raise ValueError("PostgreSQL read failed. Check service, permissions, table names and timeouts") from None


def run(*args, sql=""):
    result = subprocess.run(
        [os.environ.get("PGARBOR_BIN", "pgarbor"), *args],
        input=sql.encode(),
        check=False,
        capture_output=True,
        timeout=60,
    )
    if result.returncode:
        raise ValueError("PGArbor rejected the operation. Check CLI version and table compatibility")
    return result.stdout


def copy(source, tables, output, schema=None, columns=(), listing=False):
    if not 1 <= len(tables) <= 8 or len(set(tables)) != len(tables):
        raise ValueError("Select 1–8 distinct tables")
    if output and (output.suffix != ".pga" or os.path.lexists(output)):
        raise ValueError("Choose a new .pga output path")
    if listing and (columns or output):
        raise ValueError("--list-columns cannot be combined with --columns or --output")
    selected = selection(tables, columns)
    if schema is not None:
        data = postgres(source, schema, tables, selected, listing)
    else:
        with closing(sqlite3.connect(source.resolve(strict=True).as_uri() + "?mode=ro", uri=True)) as db:
            db.execute("PRAGMA trusted_schema = OFF")
            db.setlimit(sqlite3.SQLITE_LIMIT_LENGTH, 1024 * 1024)
            db.execute("BEGIN")
            data = list(snapshot(tables, lambda table: sqlite_table(db, table, selected.get(table)), listing))
    if listing:
        print(json.dumps(data, indent=2))
        return
    for name, _, rows, sql in data:
        print(sql.split(";", 1)[0] + f";  -- {rows.total()} rows")
    if not output:
        print("Inspection only. Use --output to copy and verify.")
        return
    with tempfile.TemporaryDirectory(dir=output.parent) as folder:
        path = Path(folder) / "snapshot.pga"
        run("init", path)
        path.chmod(0o600)
        for _, _, _, sql in data:
            run("exec", path, "--command-stdin", sql=sql)
        for name, names, rows, _ in data:
            # Reopen independently. Row order can change and duplicates matter.
            result = json.loads(run("exec", path, "--format", "json", "-c", f"SELECT * FROM {name}"))
            if any(list(row) != names for row in result) or Counter(tuple(row.values()) for row in result) != rows:
                raise ValueError(f"Verification failed for {name}")
        os.link(path, output)
    print(f"Verified {len(data)} tables and {sum(t[2].total() for t in data)} rows")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    backend = sys.argv.pop(1)
    if backend == "postgres":
        parser.add_argument("source", metavar="SERVICE")
        parser.add_argument("--schema", default="public")
    else:
        parser.add_argument("source", type=Path)
        parser.set_defaults(schema=None)
    parser.add_argument("tables", nargs="+")
    parser.add_argument("--output", type=Path)
    parser.add_argument(
        "--columns",
        action="append",
        default=[],
        metavar="TABLE=COL,COL",
        help="Copy only these columns. Repeat for every table and include all primary keys.",
    )
    parser.add_argument(
        "--list-columns", action="store_true", help="Print column metadata as JSON without reading table rows"
    )
    args = parser.parse_args()
    if not args.list_columns:
        print("Data snapshot only. Defaults, auto-numbering, indexes, other constraints and triggers are omitted.")
    try:
        copy(args.source, args.tables, args.output, args.schema, args.columns, args.list_columns)
    except (OSError, sqlite3.Error, subprocess.TimeoutExpired, ValueError) as error:
        parser.exit(1, f"Import stopped: {error}\n")
