// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { sandboxConfig, type Sandbox } from "./sandbox-config.ts";
import { identityProvider } from "./identity.ts";
import { creators, type Creators } from "./admission.ts";

type Settings = Record<string, string | undefined>;
export type Tenant = {
  sandbox?: Sandbox;
  bound: boolean;
  creators: Creators;
  origin: string;
  database: string;
  secret: string;
  provider: "github" | "workforce" | "vercel";
  settings: Settings;
};

function parse(e: Settings): Tenant | null {
  const {
    BETTER_AUTH_URL: origin,
    BETTER_AUTH_SECRET: secret,
    DATABASE_URL: database,
  } = e;
  const provider = identityProvider(e);
  if (
    !origin?.startsWith("https://") ||
    !URL.canParse(origin) ||
    !secret ||
    secret.length < 32 ||
    !database ||
    !provider
  )
    return null;
  let allowed;
  try {
    allowed = creators(e.PGARBOR_ORGANIZATION_CREATORS, provider);
  } catch {
    return null;
  }
  return {
    creators: allowed,
    bound: false,
    origin: new URL(origin).origin,
    secret,
    database,
    provider,
    settings: e,
  };
}

// Multi-host deployments are an explicit allowlist. Never fill missing fields
// from a second tenant or the single-deployment environment.
export function directoryForHosts(raw: string) {
  const sandboxIds = new Set<string>();
  const tenants = new Map<string, Tenant>();
  const secrets = new Set<string>(),
    databases = new Set<string>(),
    issuers = new Set<string>();
  const entries: unknown = JSON.parse(raw);
  if (!Array.isArray(entries) || !entries.length || entries.length > 12)
    throw Error("Invalid tenant count");
  for (const entry of entries) {
    const invalid = () => {
      throw Error("Invalid tenant configuration");
    };
    if (
      !entry ||
      typeof entry !== "object" ||
      Array.isArray(entry) ||
      Object.values(entry).some((v) => typeof v !== "string")
    )
      invalid();
    const tenant = parse(entry);
    if (
      !tenant ||
      tenant.provider !== "workforce" ||
      entry.BETTER_AUTH_URL !== tenant.origin
    )
      throw Error("Invalid tenant identity");
    const url = new URL(tenant.database);
    const host = new URL(tenant.origin).host;
    if (
      !["postgresql:", "postgres:"].includes(url.protocol) ||
      !url.hostname ||
      url.username !== "pgarbor_web" ||
      !/^\/[a-zA-Z0-9_-]+$/.test(url.pathname) ||
      (!["localhost", "127.0.0.1", "[::1]"].includes(url.hostname) &&
        url.searchParams.get("sslmode") !== "verify-full")
    )
      invalid();
    for (const key of url.searchParams.keys())
      if (
        !["sslmode", "application_name"].includes(key) ||
        url.searchParams.getAll(key).length !== 1
      )
        invalid();
    const db =
      url.hostname.toLowerCase() + ":" + (url.port || "5432") + url.pathname;
    if (
      tenants.has(host) ||
      databases.has(db) ||
      secrets.has(tenant.secret) ||
      issuers.has(entry.PGARBOR_OIDC_ISSUER)
    )
      invalid();

    tenants.set(host, { ...tenant, bound: true });
    databases.add(db);
    secrets.add(tenant.secret);
    issuers.add(entry.PGARBOR_OIDC_ISSUER);
  }
  // A broken test destination must not disable sign-in or project access.
  try {
    for (const tenant of tenants.values()) {
      const config = tenant.settings.PGARBOR_STRIPE_SANDBOX;
      if (config !== undefined)
        tenant.sandbox = sandboxConfig(config, sandboxIds);
    }
  } catch {
    for (const tenant of tenants.values()) delete tenant.sandbox;
    console.error("Sandbox billing disabled for invalid tenant configuration");
  }
  return tenants;
}

export function singleTenantFor(host: string | null, settings: Settings) {
  const tenant = parse(settings);
  if (
    tenant?.provider === "vercel" &&
    (tenant.origin !== settings.BETTER_AUTH_URL ||
      new URL(tenant.origin).host !== host?.toLowerCase())
  )
    return null;
  return tenant;
}

let configured: Map<string, Tenant> | undefined;
export function tenantFor(host: string | null) {
  const raw = process.env.PGARBOR_TENANTS;
  if (raw === undefined) return singleTenantFor(host, process.env);
  if (!configured) {
    try {
      configured = directoryForHosts(raw);
    } catch {
      console.error("Private tenant configuration rejected");
      configured = new Map();
    }
  }
  return configured.get(host?.toLowerCase() ?? "") ?? null;
}
