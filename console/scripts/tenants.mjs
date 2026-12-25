// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { directoryForHosts } from "../lib/tenants.ts";
import { controlPool } from "../lib/auth.ts";

async function verify() {
  const tenants = directoryForHosts(process.env.PGARBOR_TENANTS);
  let index = 0;
  for (const tenant of tenants.values()) {
    index++;
    const pool = controlPool(tenant);
    try {
      await pool.query("SELECT 1");
      console.log("Tenant " + index + " database binding verified");
    } catch {
      console.error(
        "Tenant " +
          index +
          " failed. Check the web login, migration and binding.",
      );
      process.exitCode = 1;
    } finally {
      await pool.end();
    }
  }
}
verify().catch(() => {
  console.error(
    "Check PGARBOR_TENANTS and the configured database connections.",
  );
  process.exitCode = 1;
});
