// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import {
  createEventEnvelope,
  createTransport,
  getEnvelopeEndpointWithUrlEncodedAuth,
  makeDsn,
  uuid4,
} from "@sentry/core";

// Never pass a request, exception or user-controlled string into the envelope.
function area(path: string) {
  for (const prefix of [
    "/api/auth",
    "/api/github",
    "/api/organizations",
    "/api/teams",
    "/api/directory",
    "/console",
    "/api",
  ]) {
    if (path === prefix || path.startsWith(prefix + "/"))
      return prefix.slice(1);
  }
  return "site";
}

export function createReporter(value?: string) {
  if (!value) return;
  if (
    !/^https:\/\/[a-f0-9]{32}@o\d+\.ingest(?:\.(?:us|de))?\.sentry\.io\/\d+$/.test(
      value,
    )
  ) {
    console.warn("PGArbor error reporting disabled. Check PGARBOR_SENTRY_DSN.");
    return;
  }
  const dsn = makeDsn(value);
  if (!dsn) return;
  const url = getEnvelopeEndpointWithUrlEncodedAuth(dsn);
  const transport = createTransport(
    {
      bufferSize: 2,
      recordDroppedEvent: () => {},
    },
    async ({ body }) => {
      if (typeof body !== "string") throw Error("Unexpected binary event");
      const response = await fetch(url, {
        method: "POST",
        headers: { "Content-Type": "application/x-sentry-envelope" },
        redirect: "error",
        credentials: "omit",
        cache: "no-store",
        signal: AbortSignal.timeout(1200),
        body,
      });
      await response.body?.cancel();
      return {
        statusCode: response.status,
        headers: {
          "retry-after": response.headers.get("retry-after"),
          "x-sentry-rate-limits": response.headers.get("x-sentry-rate-limits"),
        },
      };
    },
  );
  const next = new Map<string, number>();
  let warnAt = 0;
  return async (path: string, type: string, drill = false) => {
    const surface = drill ? "delivery-test" : area(path);
    const operation = ["render", "route", "action", "proxy"].includes(type)
      ? type
      : "unknown";
    const group = surface + " " + operation;
    const now = Date.now();
    if ((next.get(group) ?? 0) > now) return;
    next.set(group, now + 60000);
    const eventId = uuid4();
    try {
      const result = await transport.send(
        createEventEnvelope({
          event_id: eventId,
          timestamp: now / 1000,
          platform: "javascript",
          level: "error",
          message: drill
            ? "PGArbor operator delivery test"
            : "PGArbor server error in " + group,
          fingerprint: ["pgarbor-server", surface, operation],
          tags: { surface, operation },
        }),
      );
      if (
        result.statusCode &&
        result.statusCode >= 200 &&
        result.statusCode < 300
      )
        return eventId;
    } catch {
      // Never log the transport exception. It can contain the DSN.
    }
    if (now >= warnAt) {
      console.warn(
        "PGArbor server error event dropped. Check Sentry delivery and limits.",
      );
      warnAt = now + 60000;
    }
  };
}
