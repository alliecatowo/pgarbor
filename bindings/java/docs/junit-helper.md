# JUnit 5 Ephemeral Branch Helper

Isolate every JUnit 5 test on a fresh copy-on-write PGArbor branch without adding external dependencies to `bindings/java`.

```java
import io.pgarbor.PGArbor;
import java.nio.file.Path;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.jupiter.api.extension.AfterEachCallback;
import org.junit.jupiter.api.extension.BeforeEachCallback;
import org.junit.jupiter.api.extension.ExtensionContext;

public final class PGArborBranchExtension implements BeforeEachCallback, AfterEachCallback {
    private static final AtomicLong SEQ = new AtomicLong(0);

    private final PGArbor base;
    private PGArbor active;

    public PGArborBranchExtension(Path dbFile) {
        this.base = new PGArbor(dbFile);
    }

    public PGArbor branch() {
        if (active == null) {
            throw new IllegalStateException("PGArborBranchExtension is not active");
        }
        return active;
    }

    public String jdbcUrl(String baseJdbcUrl) {
        return PGArbor.branchJdbcUrl(baseJdbcUrl, branch().branch());
    }

    @Override
    public void beforeEach(ExtensionContext context) {
        String name = "junit-" + ProcessHandle.current().pid() + "-" + SEQ.incrementAndGet();
        active = base.fork(name);
    }

    @Override
    public void afterEach(ExtensionContext context) {
        if (active != null) {
            String name = active.branch();
            active = null;
            base.deleteBranch(name);
        }
    }
}
```

Use it with `@RegisterExtension`:

```java
@RegisterExtension
static final PGArborBranchExtension DB = new PGArborBranchExtension(Path.of("test.pga"));

@Test
void writesStayIsolated() {
    DB.branch().queryJson("CREATE TABLE t(id int PRIMARY KEY); INSERT INTO t VALUES (1);");
}
```
