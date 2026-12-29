# PGArbor Testcontainers Drop-In Modules

Zero-dependency container wrappers for [`ghcr.io/alliecatowo/pgarbor-postgres-dropin`](https://github.com/alliecatowo/pgarbor/pkgs/container/pgarbor-postgres-dropin) (~50 ms cold startup, copy-on-write branching over the PostgreSQL wire protocol).

Both wrappers use only each language's standard library plus the local `docker` CLI, pass passwords via environment variable names (not argv), enable `--branch-routing --auto-branch` by default, and poll TCP readiness with short intervals to preserve sub-100 ms startup.

## Python (`bindings/testcontainers/python/`)

```python
from pgarbor_container import PGArborContainer

with PGArborContainer() as pg:
    url = pg.get_connection_url()
    with pg.with_ephemeral_branch() as br:
        # Isolated CoW branch routed via database%40<branch>
        print(br.name, br.url)
```

Run unit tests (mocked Docker, no daemon required):

```bash
python3 -m unittest bindings/testcontainers/python/test_container.py
```

## Node.js (`bindings/testcontainers/node/`)

```js
const { PGArborContainer } = require('./bindings/testcontainers/node');

const pg = new PGArborContainer();
await pg.start();
try {
  const url = pg.getConnectionUrl();
  await pg.withEphemeralBranch(async (branchUrl, branchName) => {
    console.log(branchName, branchUrl);
  });
} finally {
  await pg.stop();
}
```

Run unit tests (mocked Docker, no daemon required):

```bash
node --test bindings/testcontainers/node/index.test.js
```

## License

Distributed under [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0).
