+++
title = "Local dashboard"
weight = 15
+++

Open a directory of PGArbor files in a local web console. You can create databases, inspect tables, run SQL and compare branches. The dashboard launches the CLI on your machine. Files persist after the browser closes.

![The SQL editor on a branch with inventory results](../../console.png)

## Start the console

With the [CLI installed](@/docs/quickstart.md) and Node.js 22.12+ on your PATH, open a terminal in a trusted directory of disposable databases and run

```sh
pgarbor dashboard start
```

First launch requires npm and network access to fetch locked dependencies. The CLI builds the embedded dashboard under `~/.pgarbor/dashboard` and reuses the build. You can remove this cache while the dashboard is stopped. Database files stay in the directory you selected.

Open the **private URL** printed in the terminal. Anyone with that URL and access to your loopback listener can write your files. Keep it out of logs and screenshots. Stop the process with Ctrl+C.

## Choose a directory

```sh
pgarbor dashboard start --dir "$HOME/pgarbor-dev" --port 8080
```

The directory defaults to `PGARBOR_DIR` or the current working directory. The default port is selected automatically. The dashboard lists regular files ending in `.pga` directly inside the directory. Stop any server holding the same file before you open it. Each SQL run uses a fresh CLI process, so submit transactions together.

## Compare a change

Create a database and run this on `main`.

```sql
CREATE TABLE notes (id int PRIMARY KEY, body text);
INSERT INTO notes VALUES (1, 'first draft');
```

Create a branch from `main`, select the new branch and run

```sql
ALTER TABLE notes ADD COLUMN published boolean DEFAULT false;
SELECT * FROM notes;
```

Compare its schema with `main` to see the new column. For row changes, run the same query on each branch. A schema diff only describes structure.
