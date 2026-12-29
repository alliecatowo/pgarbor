# PGArbor for .NET (Starter SDK)

Zero-dependency .NET 8+ starter SDK wrapping the local `pgarbor --json` CLI and providing Wave 30 branch-routing URL helpers (`database%40branch`).

> **Status:** Starter scaffolding (`#139`). Requires a matching `pgarbor` binary on `PATH` (or passed to the constructor). For Npgsql / EF Core wire queries, pass the routed database name from `PGArborClient.BranchUrl(...)`.

## Usage

```csharp
using PGArbor;

var db = new PGArborClient("orchard.pga");
await db.InitAsync();

var routed = PGArborClient.BranchUrl("postgres://postgres@127.0.0.1:5432/postgres", "feat/login");

await db.WithEphemeralBranchAsync(async scratch =>
    await scratch.QueryAsync("SELECT 1"));
```

## License

Distributed under [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0).
