# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Copy a bounded SQLite snapshot into a fresh local development database."""

import argparse
import json
import os
import re
import sqlite3
import subprocess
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
    if kind == "bigint" and type(value) is int:
        return str(value)
    if kind == "text" and isinstance(value, str) and "\0" not in value:
        # Keep SQL syntax and backslashes inside a distinct dollar-quoted literal.
        tag = "$pga"
        while tag in value:
            tag += "x" * len(tag)
        return tag + "$" + value + tag + "$"
    raise ValueError(f"Unexpected SQLite storage class or NUL in {kind} column")


def snapshot(db, tables):
    db.execute("PRAGMA trusted_schema = OFF")
    db.setlimit(sqlite3.SQLITE_LIMIT_LENGTH, 1024 * 1024)
    db.execute("BEGIN")
    remaining = 4 * 1024 * 1024
    for table in tables:
        name = identifier(table)
        if not db.execute(
            "SELECT 1 FROM pragma_table_list WHERE schema='main' AND name=? AND type='table'",
            (table,),
        ).fetchone() or table.lower().startswith("sqlite_"):
            raise ValueError(f"Expected an ordinary table named {name} (case sensitive)")
        columns = db.execute(f"PRAGMA main.table_xinfo({name})").fetchall()
        if not 1 <= len(columns) <= 32:
            raise ValueError("Expected 1–32 columns")
        definitions, keys, kinds, names = [], [], [], []
        for _, col, declared, required, _, key, hidden in columns:
            field = identifier(col)
            kind = {"INTEGER": "bigint", "INT": "bigint", "TEXT": "text"}.get(declared.upper())
            if hidden or not kind:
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
        for index, row in enumerate(db.execute(f"SELECT * FROM main.{name} LIMIT 1001")):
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


def copy(source, tables, output):
    if not 1 <= len(tables) <= 8 or len(set(tables)) != len(tables):
        raise ValueError("Select 1–8 distinct tables")
    if output and (output.suffix != ".pga" or os.path.lexists(output)):
        raise ValueError("Choose a new .pga output path")
    with closing(sqlite3.connect(source.resolve(strict=True).as_uri() + "?mode=ro", uri=True)) as db:
        data = list(snapshot(db, tables))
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
    parser.add_argument("source", type=Path)
    parser.add_argument("tables", nargs="+")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    print("Data snapshot only. Defaults, auto-numbering, indexes, other constraints and triggers are omitted.")
    try:
        copy(args.source, args.tables, args.output)
    except (OSError, sqlite3.Error, subprocess.TimeoutExpired, ValueError) as error:
        parser.exit(1, f"Import stopped: {error}\n")
