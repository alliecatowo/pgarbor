+++
title = "Import from PostgreSQL"
weight = 16
+++

Copy a few tables from a PostgreSQL development database into a local PGArbor file. Run your application queries against a branch of that file while the source stays read-only. The task runs on your machine and does not send rows to PGArbor Cloud.

Use a trusted, sanitized data set. This is a point-in-time development copy. It does not replicate subsequent changes or replace your PostgreSQL backup.

## Choose a source

From a [PGArbor checkout](/contribute/), build the CLI with `mise run build`. The import task uses uv to load Psycopg. Use a named PostgreSQL connection service with a role that can read the selected tables. Keep credentials in your existing PostgreSQL password file or credential configuration.

For example, add a service like this to your local `~/.pg_service.conf` on macOS or Linux. Adjust the connection details for your development server. If you already have a service, use its name instead. For a remote service, use the TLS and certificate settings required by your provider.

```ini
[shop_dev]
host=127.0.0.1
port=5432
dbname=shop
user=reader
```

## Check what will transfer

Assume a schema named `demo` with tables named `customers` and `orders`. Supply their exact names. Omit `--schema demo` for the public schema.

```bash
mise run import-postgres -- shop_dev --schema demo customers orders
```

This reads the selected data and prints proposed table definitions and counts. It creates no PGArbor file. Check the definitions before proceeding. A later copy starts a fresh transaction, so the counts may change.

| Source | Local copy |
| --- | --- |
| smallint, integer, bigint | Same integer width |
| boolean | True, false and null |
| text, varchar | Text without a length restriction |
| Primary keys | Key columns in their original order |
| NOT NULL | Explicit non-null requirement |

The copy preserves current identity and serial values. Supply future IDs yourself. Defaults, sequences, foreign keys, checks, additional uniqueness rules, collations, secondary indexes, roles and triggers stay behind.

## Copy only selected columns

Keep private fields out of the file from the start. Run this command to list column names, mapped types and primary keys without reading table rows. Use a fresh filename for the metadata. Table and column names can be sensitive too.

```bash
mise run import-postgres -- shop_dev --schema demo customers orders --list-columns > columns.json
```

For example, keep only customer IDs and the order fields needed to total units. The following command inspects the selected rows without writing a database.

```bash
mise run import-postgres -- shop_dev --schema demo customers orders \
  --columns customers=id --columns orders=id,customer_id,units
```

If you use any `--columns` option, include one for every table and keep every primary key column. Names are case-sensitive. The importer selects those columns at the source, in source order. Newly added columns stay out. Unsupported non-key fields can be omitted. The selected values still need review, especially IDs and free text. This does not anonymize data.

To save the reduced copy, append `--output target/reduced.pga` **to the same command with the column options**. The next example lists its columns explicitly. Adjust them to match your schema.

## Make a verified copy

Choose a new filename on a local filesystem that supports hard links. The task reads all tables within one read-only repeatable-read transaction, then closes the source connection. It builds a temporary file on the destination filesystem, reopens each table and compares rows including duplicate counts. It publishes the file only after every comparison passes. An existing path stops the import.

```bash
mise run import-postgres -- shop_dev --schema demo customers orders --columns customers=id --columns orders=id,customer_id,units --output target/shop-dev.pga
mise exec -- target/debug/pgarbor exec target/shop-dev.pga -c 'SELECT COUNT(*) FROM orders'
```

All tables land in the local public schema. Quote mixed-case names in SQL. Compare a few application results against your source snapshot, then [create a branch](/docs/branching/) for the next schema change.

For a disposable file up to 1 MiB, [test SQL locally and import into Cloud](/docs/platform/#import-a-local-database). Choose a new project or a private preview of your own data.

## Understand a refusal

- **Connection or read failed** — Check the service name, reader access, schema spelling and table names. The task sets an eight-second connection timeout, a three-second lock timeout and a 15-second statement timeout.
- **Unsupported table** — Use ordinary standalone tables. Views, inheritance, partitions, row-level security and generated columns are excluded. Keep source controls intact. Have the owner prepare a separate sanitized fixture if necessary.
- **Unsupported type** — The importer rejects types outside the table above, including domains, timestamps, numeric and JSON. Review explicit conversions in a separate fixture. For a small text extract, try [CSV import](/docs/playground/#import-your-own-csv).
- **Size limit** — Select 1–8 tables with at most 32 columns and 1,000 rows each. Text is limited to 1 MiB per row and combined encoded SQL values to 4 MiB. Use simple identifiers up to 63 ASCII letters, digits or underscores, beginning with a letter or underscore.
- **Verification failed** — Try one table at a time. Check your local build and [compatibility notes](/docs/compatibility/). The task allows 60 seconds per CLI call.
