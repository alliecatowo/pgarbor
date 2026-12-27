// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
type Binding = { organization: string; customer: string; subscription: string };
export type Sandbox = { secret: string; bindings: Binding[] };

// Only the private, host-bound tenant directory can enable this receiver.
export function sandboxConfig(raw: string, seen: Set<string>): Sandbox {
  const config = JSON.parse(raw);
  const unique = (value: unknown, pattern: RegExp) => {
    if (typeof value !== "string" || !pattern.test(value) || seen.has(value))
      throw Error("Invalid sandbox binding");
    seen.add(value);
  };
  unique(config?.secret, /^whsec_[a-zA-Z0-9]{24,255}$/);
  if (
    !Array.isArray(config.bindings) ||
    !config.bindings.length ||
    config.bindings.length > 100
  )
    throw Error("Invalid sandbox configuration");
  const orgs = new Set();
  for (const row of config.bindings) {
    if (
      typeof row?.organization !== "string" ||
      !row.organization.trim() ||
      row.organization.length > 256 ||
      orgs.has(row.organization)
    )
      throw Error("Invalid sandbox organization");
    orgs.add(row.organization);
    unique(row.customer, /^cus_[a-zA-Z0-9]{1,128}$/);
    unique(row.subscription, /^sub_[a-zA-Z0-9]{1,128}$/);
  }
  return config;
}
