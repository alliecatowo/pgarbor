# PGArbor for PHP (Starter SDK)

Zero-dependency PHP 8.1+ starter SDK wrapping the local `pgarbor --json` CLI and providing Wave 30 branch-routing URL helpers (`database%40branch`).

> **Status:** Starter scaffolding (`#139`). Requires a matching `pgarbor` binary on `PATH` (or passed as the third constructor argument). For PDO (`pdo_pgsql`) / Doctrine / Laravel queries, point your DSN at `PGArbor::branchUrl($url, $branch)`.

## Usage

```php
<?php

use PGArbor\PGArbor;

$db = new PGArbor('orchard.pga');
$db->init();

$routed = PGArbor::branchUrl('postgres://postgres@127.0.0.1:5432/postgres', 'feat/login');

$db->withEphemeralBranch(static function (PGArbor $scratch): array {
    return $scratch->query('SELECT 1');
});
```

## License

Distributed under [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0).
