// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Keep a positive list even for endpoints that already redact credentials.
// Never copy a newly added API field or a nested object into an export.
function fields(value: unknown, names: string) {
  if (!value || typeof value !== "object") throw Error();
  return Object.fromEntries(
    names.split(" ").map((name) => {
      const item = (value as Record<string, unknown>)[name];
      if (
        item !== null &&
        !["string", "boolean", "number"].includes(typeof item)
      )
        throw Error();
      return [name, item];
    }),
  );
}
function rows(value: unknown, names: string) {
  if (!Array.isArray(value)) throw Error();
  return value.map((item) => fields(item, names));
}

export async function accountRecords(owner: string, username: string) {
  const started = new Date().toISOString();
  async function read(path: string) {
    const response = await fetch("/api/free/" + path, {
      headers: { "x-workspace-owner": owner },
      cache: "no-store",
      redirect: "error",
      signal: AbortSignal.timeout(20000),
    });
    if (!response.ok) throw Error();
    return response.json();
  }
  // All four endpoints check the signed-in owner. /me does not do this.
  const [identity, history, usage, pilot] = await Promise.all([
    read("security"),
    read("security/events"),
    read("usage"),
    read("pilot-interest"),
  ]);
  if (
    history.version !== 1 ||
    usage.format !== "pgarbor-usage-v1" ||
    typeof identity.password !== "boolean" ||
    typeof identity.linked !== "boolean"
  )
    throw Error();
  return {
    format: "pgarbor-account-records-v1",
    username,
    started,
    finished: new Date().toISOString(),
    signIn: {
      passwordSet: identity.password,
      githubLinked: identity.linked,
      loginAddress: identity.email
        ? fields(identity.email, "address").address
        : null,
      recoveryExpires: fields(identity, "recoveryExpires").recoveryExpires,
      sessions: rows(identity.sessions, "device current createdAt expiresAt"),
      passkeys: rows(identity.passkeys, "name createdAt"),
    },
    securityEvents: rows(history.events, "event utc area action ref"),
    usage: {
      ...fields(
        usage,
        "today since transfer_start daily_limit used recorded_today",
      ),
      storage:
        usage.storage === null
          ? null
          : fields(
              usage.storage,
              "current_bytes history_bytes checkpoint_bytes preview_bytes staged_bytes total_bytes active_previews",
            ),
      requests: rows(usage.requests, "day scope requests timed cpu_ms wall_ms"),
      samples: rows(usage.samples, "day samples mean_bytes peak_bytes"),
      transfers: rows(usage.transfers, "day scope bytes"),
    },
    pilotInterest:
      pilot.interest === null
        ? null
        : fields(pilot.interest, "version plan term cents workflow updated"),
  };
}
