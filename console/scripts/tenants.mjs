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
      if (tenant.settings.PGARBOR_STRIPE_SANDBOX !== undefined) {
        if (!tenant.sandbox) throw Error();
        const ids = tenant.sandbox.bindings.map((b) => b.organization);
        const result = await pool.query(
          "SELECT id FROM public.organization WHERE id=ANY($1::text[])",
          [ids],
        );
        if (result.rowCount !== ids.length) throw Error();
        await pool.query(
          "SELECT event_id FROM public.pga_sandbox_events LIMIT 0",
        );
      }
      console.log("Tenant " + index + " database binding verified");
    } catch {
      console.error(
        "Tenant " +
          index +
          " failed. Check the web login, migration, binding and any sandbox organizations.",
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
