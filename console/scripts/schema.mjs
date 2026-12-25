// Print a reviewable SQL plan. Schema changes are never applied at startup.
import { getMigrations } from "better-auth/db/migration";
import { getAuth } from "../lib/auth.ts";
import { tenantFor } from "../lib/tenants.ts";
const tenant = tenantFor(process.argv[2] ?? null);
if (!tenant) throw Error("Configure an identity and pass the tenant hostname");
const plan = await getMigrations(getAuth(tenant).options);
console.log(await plan.compileMigrations());
