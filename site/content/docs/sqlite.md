+++
title = "Import from SQLite"
weight = 16
+++

Bring selected tables from a trusted SQLite development database into a new local PGArbor file. Inspect the proposed schema first, then copy the rows and verify the result without uploading either database. For a spreadsheet, use [CSV import](/docs/playground/#import-your-own-csv).

## Create a small sample

From a [PGArbor checkout](/contribute/) with mise tools installed, build the CLI. The following example creates a fresh SQLite file in the repository’s ignored target directory. Skip the Python step if you already have a consistent SQLite backup.

```bash
mise run build
mise exec -- python3 - <<'PY'
import sqlite3
from pathlib import Path
source = Path("target/shop.sqlite")
source.touch(exist_ok=False)
db = sqlite3.connect(source)
db.executescript("""
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, units INT);
INSERT INTO customers VALUES (1, 'June'), (2, 'Ari');
INSERT INTO orders VALUES (10, 1, 4), (11, 1, 5), (12, 2, 2);
""")
db.close()
PY
```

## Inspect before copying

List each table by its exact name. Without an output path the task opens SQLite read-only, checks the selected values and prints proposed definitions and row counts. Expect two customers and three orders.

```bash
mise run import-sqlite -- target/shop.sqlite customers orders
```

Review the definitions before continuing. This creates a development snapshot. Keep your source database and application migrations.

- **Columns** map from SQLite `INT` and `INTEGER` to PGArbor `bigint`, and from `TEXT` to `text`. Names retain their case. Quote mixed-case names in SQL.
- **Keys** preserve explicit primary key column order and explicit non-null requirements. Assign new IDs yourself. Row IDs, auto-numbering, defaults, collations, indexes, unique constraints outside the primary key, foreign keys, checks and triggers do not transfer.
- **Unsupported input** includes views, virtual tables, generated columns, null primary keys, blobs, floating-point values, embedded NULs and values with a storage class that disagrees with the declared type. Create a separate staging table with explicit types and review conversions in SQLite first.

## Copy only selected columns

Keep private fields out of the file from the start. Run this command to list column names, mapped types and primary keys without reading table rows. Use a fresh filename for the metadata. Table and column names can be sensitive too.

```bash
mise run import-sqlite -- target/shop.sqlite customers orders --list-columns > columns.json
```

For example, keep only customer IDs and the order fields needed to total units. The following command inspects the selected rows without writing a database.

```bash
mise run import-sqlite -- target/shop.sqlite customers orders \
  --columns customers=id --columns orders=id,customer_id,units
```

If you use any `--columns` option, include one for every table and keep every primary key column. Names are case-sensitive. The importer selects those columns at the source, in source order. Newly added columns stay out. Unsupported non-key fields can be omitted. The selected values still need review, especially IDs and free text. This does not anonymize data.

To save the reduced copy, append `--output target/reduced.pga` **to the same command with the column options**. The next example lists its columns explicitly. Adjust them to match your schema.

## Copy and verify

Choose a new path in a trusted local directory. The task reads all selected tables in one transaction. It builds a private temporary database, reopens it with the CLI and compares every row, including duplicate counts, regardless of order. It publishes the file only after verification. The destination filesystem must support hard links.

```bash
mise run import-sqlite -- target/shop.sqlite customers orders --columns customers=id,name --columns orders=id,customer_id,units --output target/shop.pga
mise exec -- target/debug/pgarbor exec target/shop.pga -c \
  'SELECT c.name, SUM(o.units) FROM customers c JOIN orders o ON c.id = o.customer_id GROUP BY c.name ORDER BY c.name'
```

Expect **Ari** with 2 units and **June** with 9. If the destination exists, select a fresh filename. If verification fails, check column types and try one table at a time. [Branch the file](/docs/branching/) before changing the schema. Test application queries against the copy before relying on it.

For a disposable file up to 1 MiB, [test SQL locally and import into Cloud](/docs/platform/#import-a-local-database). Choose a new project or a private preview of your own data.

## Snapshot limits

Select 1–8 ordinary tables with up to 32 columns and 1,000 rows each. Use names of up to 63 ASCII letters, digits and underscores starting with a letter or underscore. SQLite records are limited to 1 MiB and the combined encoded SQL values to 4 MiB. Each CLI call has a 60-second timeout. PGArbor can reject additional schemas or values. A successful comparison covers the captured rows only. It does not establish equivalent behavior for future writes.
