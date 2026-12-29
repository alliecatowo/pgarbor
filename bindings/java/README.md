# PGArbor for Java (Starter SDK)

Zero-dependency Java 17+ starter SDK wrapping the local `pgarbor --json` CLI and providing Wave 30 branch-routing helpers for PostgreSQL URLs and JDBC (`pgjdbc`).

> **Status:** Starter scaffolding (`#139`). Requires a matching `pgarbor` binary on `PATH` (or passed to the constructor). For production queries over JDBC, start `pgarbor serve --branch-routing` and connect via `PGArbor.branchJdbcUrl(...)`.

## Usage

```java
import io.pgarbor.PGArbor;
import java.nio.file.Path;

var db = new PGArbor(Path.of("orchard.pga"));
db.init();

String routed = PGArbor.branchUrl("postgres://postgres@127.0.0.1:5432/postgres", "feat/login");
String jdbc = PGArbor.branchJdbcUrl("jdbc:postgresql://127.0.0.1:5432/postgres", "feat/login");

db.withEphemeralBranch("test", scratch -> scratch.queryJson("SELECT 1"));
```

See [docs/junit-helper.md](docs/junit-helper.md) for a JUnit 5 `@RegisterExtension` pattern.

## License

Distributed under [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0).
