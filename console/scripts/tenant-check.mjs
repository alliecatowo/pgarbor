// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { tenantFor } from "../lib/tenants.ts";
import { controlPool } from "../lib/auth.ts";

export async function bindAndCheck(migration, origin, secondOrigin) {
  const first = tenantFor(new URL(origin).host);
  const second = tenantFor(new URL(secondOrigin).host);
  assert(first && second);
  assert.equal(tenantFor("unknown.example.org"), null);
  assert.equal(tenantFor(null), null);
  const bind = (db, tenant) =>
    execFileSync(
      process.execPath,
      [
        "scripts/control.mjs",
        "bind",
        tenant.origin,
        tenant.settings.PGARBOR_OIDC_ISSUER,
      ],
      {
        env: { PATH: process.env.PATH, PGARBOR_MIGRATION_URL: db },
        encoding: "utf8",
        stdio: "pipe",
        timeout: 60000,
      },
    );
  const check = async (tenant) => {
    const pool = controlPool(tenant);
    try {
      await assert.rejects(
        pool.query("SELECT 1"),
        /Control database tenant mismatch/,
      );
    } finally {
      await pool.end();
    }
  };
  await check({ ...first, origin: "https://unbound.example.org" });
  assert.match(bind(migration, first), /Tenant binding verified/);
  assert.match(bind(migration, first), /Tenant binding verified/);
  assert.throws(
    () => bind(migration, second),
    (e) => e.status === 1 && e.stderr.includes("already bound"),
  );
  assert.match(
    bind(migration.replace(/\/postgres$/, "/forest"), second),
    /Tenant binding verified/,
  );
  assert.match(
    execFileSync(process.execPath, ["scripts/tenants.mjs"], {
      env: {
        PATH: process.env.PATH,
        PGARBOR_TENANTS: process.env.PGARBOR_TENANTS,
      },
      encoding: "utf8",
    }),
    /Tenant 2 database binding verified/,
  );
  await check({ ...second, database: first.database });
  await check({ ...first, settings: second.settings });
  console.log(
    "Unbound, mismatched database and mismatched issuer checks passed",
  );
}
