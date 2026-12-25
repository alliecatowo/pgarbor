# PGArbor for Go

Install the matching PGArbor CLI and add it to PATH. This Go 1.22+ adapter uses the CLI's JSON interface and requires no cgo. Set DB.Binary to select an executable. Each operation opens a fresh session, so send transactions together. Use trusted SQL only. Query output is buffered and numbers use json.Number.

```go
import (
    "context"
    "github.com/alliecatowo/pgarbor/bindings/go"
)

func trial(ctx context.Context) error {
    db := pgarbor.DB{File: "orchard.pga"}
    if err := db.Init(ctx); err != nil { return err }
    preview, err := db.Fork(ctx, "review")
    if err != nil { return err }
    _, err = preview.Query(ctx, "SELECT 42")
    return err
}
```

Distributed under [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0).
