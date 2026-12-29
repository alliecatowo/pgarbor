# PGArbor for Swift (Starter SDK)

Zero-dependency Swift 5.9+ starter SDK (Foundation only) wrapping the local `pgarbor --json` CLI and providing Wave 30 branch-routing URL helpers (`database%40branch`).

> **Status:** Starter scaffolding (`#139`). Requires a matching `pgarbor` binary on `PATH` (or passed via `binary:`).

## Usage

```swift
import PGArbor

let db = try PGArborClient(file: "orchard.pga")
_ = try db.initDatabase()

let routed = try PGArborClient.branchURL("postgres://postgres@127.0.0.1:5432/postgres", branch: "feat/login")

try db.withEphemeralBranch { scratch in
    _ = try scratch.query("SELECT 1")
}
```

## License

Distributed under [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0).
