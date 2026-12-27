import { betterAuth } from "better-auth";
import { canCreate, canRegister } from "./admission.ts";
import { directory } from "./directory.mjs";
import { workforce, socialProviders } from "./identity.ts";
import { Pool } from "pg";
import type { Tenant } from "./tenants.ts";

const pools = new Map<string, Pool>();
export function controlPool(tenant: Tenant) {
  const existing = pools.get(tenant.origin);
  if (existing) return existing;
  const pool = new Pool({
    connectionString: tenant.database,
    max: 3,
    onConnect: async (client) => {
      // Compare the actual database with the configured origin and issuer.
      // Two different connection URLs can point to the same database.
      const { rows } = await client.query(
        "SELECT origin,issuer FROM public.pga_tenant",
      );
      if (!tenant.bound && !rows.length) return;
      if (
        !tenant.bound ||
        rows.length !== 1 ||
        rows[0].origin !== tenant.origin ||
        rows[0].issuer !== tenant.settings.PGARBOR_OIDC_ISSUER
      )
        throw Error("Control database tenant mismatch");
    },
    connectionTimeoutMillis: 5000,
  });
  pool.on("error", () => console.error("Control database connection lost"));
  pools.set(tenant.origin, pool);
  return pool;
}
function createAuth(tenant: Tenant) {
  const e = tenant.settings;
  const oidc = tenant.provider === "workforce";
  // The directory only needs the provider subject after sign-in.
  const discardTokens = async () => ({
    data: {
      accessToken: null,
      refreshToken: null,
      idToken: null,
      accessTokenExpiresAt: null,
      refreshTokenExpiresAt: null,
    },
  });
  const database = controlPool(tenant);
  return betterAuth({
    baseURL: tenant.origin,
    secret: tenant.secret,
    database,
    account: { accountLinking: { enabled: false } },
    databaseHooks: {
      user: {
        create: {
          before: async (person) => {
            if (!(await canRegister(tenant.creators, person, database)))
              return false;
          },
        },
      },
      account: {
        create: { before: discardTokens },
        update: { before: discardTokens },
      },
    },
    socialProviders: socialProviders(e),
    plugins: [
      directory((person) => canCreate(tenant.creators, person)),
      ...(oidc ? [workforce(e)] : []),
    ],
    rateLimit: { enabled: true, storage: "database" },
  });
}
const instances = new Map<string, ReturnType<typeof createAuth>>();
export function getAuth(tenant: Tenant) {
  let auth = instances.get(tenant.origin);
  if (!auth) {
    auth = createAuth(tenant);
    instances.set(tenant.origin, auth);
  }
  return auth;
}
