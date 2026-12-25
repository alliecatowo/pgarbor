import { betterAuth } from "better-auth";
import { directory } from "./directory.mjs";
import { identityProvider, workforce } from "./identity.ts";
import { Pool } from "pg";
export function authReady() {
  const e = process.env;
  return Boolean(
    e.BETTER_AUTH_URL?.startsWith("https://") &&
    e.BETTER_AUTH_SECRET &&
    e.BETTER_AUTH_SECRET.length >= 32 &&
    e.DATABASE_URL &&
    identityProvider(e),
  );
}
let pool: Pool | undefined;
export function controlPool() {
  if (!authReady()) throw Error("Configure managed identity first");
  if (pool) return pool;
  pool = new Pool({
    connectionString: process.env.DATABASE_URL,
    max: 3,
    connectionTimeoutMillis: 5000,
  });
  pool.on("error", () => console.error("Control database connection lost"));
  return pool;
}
function createAuth() {
  if (!authReady()) throw Error("Configure managed identity first");
  const e = process.env;
  const oidc = identityProvider(e) === "workforce";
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
  return betterAuth({
    baseURL: e.BETTER_AUTH_URL,
    secret: e.BETTER_AUTH_SECRET,
    database: controlPool(),
    account: { accountLinking: { enabled: false } },
    databaseHooks: {
      account: {
        create: { before: discardTokens },
        update: { before: discardTokens },
      },
    },
    socialProviders: oidc
      ? {}
      : {
          github: {
            clientId: e.GITHUB_CLIENT_ID!,
            clientSecret: e.GITHUB_CLIENT_SECRET!,
          },
        },
    plugins: [directory(), ...(oidc ? [workforce(e)] : [])],
    rateLimit: { enabled: true, storage: "database" },
  });
}
let instance: ReturnType<typeof createAuth> | undefined;
export function getAuth() {
  return (instance ??= createAuth());
}
