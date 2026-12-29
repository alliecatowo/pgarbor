# PGArbor for Go

Zero-dependency Go 1.22+ SDK and standard `database/sql` driver for PGArbor. No cgo required.

Install the matching `pgarbor` CLI and add it to `PATH`, or set `DB.Binary` / `?binary=...` to select an executable.

## Persistent Wire Session (`db.Open`)

`db.Open` launches a managed `pgarbor serve --port 0 --branch-routing` process and keeps a persistent PostgreSQL v3 wire connection open so repeated queries avoid spawning a subprocess per call. Use `pgarbor.Connect` to connect directly to an existing `postgres://` URL without starting a server.

```go
package main

import (
    "context"
    "errors"
    "fmt"

    pgarbor "github.com/alliecatowo/pgarbor/bindings/go"
)

func run(ctx context.Context) error {
    db := pgarbor.DB{File: "orchard.pga"}
    if err := db.Init(ctx); err != nil {
        return err
    }

    conn, err := db.Open(ctx)
    if err != nil {
        return err
    }
    defer conn.Close()

    if _, err := conn.Exec(ctx, "CREATE TABLE items (id bigint PRIMARY KEY, name text, active boolean)"); err != nil {
        return err
    }

    tx, err := conn.Begin(ctx)
    if err != nil {
        return err
    }
    defer tx.Rollback(ctx)

    if _, err := tx.Exec(ctx, "INSERT INTO items (id, name, active) VALUES ($1, $2, $3)", 1, "honeycrisp", true); err != nil {
        var pgErr *pgarbor.PGError
        if errors.As(err, &pgErr) {
            return fmt.Errorf("SQLSTATE %s: %s", pgErr.Code, pgErr.Message)
        }
        return err
    }
    if err := tx.Commit(ctx); err != nil {
        return err
    }

    res, err := conn.QueryParams(ctx, "SELECT id, name, active FROM items WHERE id = $1", 1)
    if err != nil {
        return err
    }
    fmt.Println(res[0].Rows)
    return nil
}
```

## Standard `database/sql` Driver

Importing `github.com/alliecatowo/pgarbor/bindings/go` registers the `"pgarbor"` driver.

Supported DSN forms:
- `file:///abs/path/app.pga?branch=main` (managed server, shared across open connections to the same file via refcounting)
- `app.pga?branch=feat&binary=/path/to/pgarbor` (managed server with relative path and branch routing)
- `postgres://user:pass@127.0.0.1:5432/postgres%40feat?sslmode=disable` (direct wire connection, no subprocess spawned)

Supported authentication methods: `trust`, `password` (cleartext), `md5`, and `SCRAM-SHA-256` (pure Go stdlib).

```go
package main

import (
    "context"
    "database/sql"
    "fmt"

    _ "github.com/alliecatowo/pgarbor/bindings/go"
)

func runSQL(ctx context.Context, path string) error {
    db, err := sql.Open("pgarbor", "file://"+path+"?branch=main")
    if err != nil {
        return err
    }
    defer db.Close()

    if _, err := db.ExecContext(ctx, "CREATE TABLE notes (id int PRIMARY KEY, body text)"); err != nil {
        return err
    }

    stmt, err := db.PrepareContext(ctx, "INSERT INTO notes (id, body) VALUES ($1, $2)")
    if err != nil {
        return err
    }
    defer stmt.Close()

    if _, err := stmt.ExecContext(ctx, 1, "hello from database/sql"); err != nil {
        return err
    }

    var body string
    if err := db.QueryRowContext(ctx, "SELECT body FROM notes WHERE id = $1", 1).Scan(&body); err != nil {
        return err
    }
    fmt.Println(body)
    return nil
}
```

## One-Shot CLI API

Existing `DB.Query`, `DB.Fork`, `DB.Branches`, `DB.Diff`, `DB.Undo`, `DB.Reset`, `DB.Snapshot`, `DB.WithEphemeralBranch`, `DB.Status`, `DB.Compact`, `DB.Doctor`, and `DB.StartServer` methods remain unchanged. Each `DB.Query` opens a fresh CLI process and session, so send multi-statement transactions in one call. Numbers in `Result.Rows` use `json.Number`, and SQL `NULL` is `nil`.

Distributed under [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0).
