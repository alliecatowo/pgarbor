import { betterAuth } from "better-auth";
import { directory } from "./directory.mjs";
import { Pool } from "pg";
export function authReady() {
  const e = process.env;
  return Boolean(
    e.BETTER_AUTH_URL?.startsWith("https://") &&
    e.BETTER_AUTH_SECRET &&
    e.BETTER_AUTH_SECRET.length >= 32 &&
    e.DATABASE_URL &&
    e.GITHUB_CLIENT_ID &&
    e.GITHUB_CLIENT_SECRET,
  );
}
function createAuth() {
  if (!authReady()) throw Error("Configure managed identity first");
  const e = process.env;
  return betterAuth({
    baseURL: e.BETTER_AUTH_URL,
    secret: e.BETTER_AUTH_SECRET,
    database: new Pool({
      connectionString: e.DATABASE_URL,
      max: 3,
      connectionTimeoutMillis: 5000,
    }),
    socialProviders: {
      github: {
        clientId: e.GITHUB_CLIENT_ID!,
        clientSecret: e.GITHUB_CLIENT_SECRET!,
      },
    },
    plugins: [directory()],
    rateLimit: { enabled: true, storage: "database" },
  });
}
let instance: ReturnType<typeof createAuth> | undefined;
export function getAuth() {
  return (instance ??= createAuth());
}
