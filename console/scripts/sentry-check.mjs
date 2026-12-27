// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Exercise the actual production Next.js entry point, with no external traffic.
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const key = "0123456789abcdef0123456789abcdef";
const dsn = "https://" + key + "@o42.ingest.us.sentry.io/7";
const secret = "private-fixture-42";
const warnings = [];
const calls = [];
let respond = () => new Response(null, { status: 200 });
globalThis.fetch = async (url, options) => {
  calls.push({ url, options });
  return respond(options);
};
console.warn = (...values) => warnings.push(values.join(" "));
process.env.NODE_ENV = "production";
process.env.VERCEL_ENV = "preview";
process.env.PGARBOR_SENTRY_DSN = dsn;
const { register, onRequestError } = createRequire(import.meta.url)(
  "../.next/server/instrumentation.js",
);
function fault(path = "/api/teams/" + secret, type = "route") {
  return onRequestError(
    Object.assign(Error("SELECT " + secret), { digest: secret, cause: secret }),
    {
      path: "/" + secret,
      method: secret,
      headers: { cookie: secret, authorization: secret },
    },
    { routePath: path, routeType: type, routerKind: "App Router" },
  );
}

await register();
await fault();
process.env.VERCEL_ENV = "production";
delete process.env.PGARBOR_SENTRY_DSN;
await register();
await fault();
for (const invalid of [
  dsn.replace("https:", "http:"),
  dsn.replace("sentry.io", "sentry.io.example.com"),
  dsn + "?token=" + secret,
  dsn.replace(key, key + ":" + secret),
  dsn + "/other",
]) {
  process.env.PGARBOR_SENTRY_DSN = invalid;
  await register();
  await fault();
}
assert.equal(calls.length, 0);
assert.equal(warnings.length, 5);
process.env.PGARBOR_SENTRY_DSN = dsn;
await register();
await Promise.all([fault(), fault(), fault("/api/teams/other")]);
assert.equal(calls.length, 1);
const [{ url, options }] = calls;
assert.equal(
  url,
  "https://o42.ingest.us.sentry.io/api/7/envelope/?sentry_version=7&sentry_key=" +
    key,
);
assert.equal(options.method, "POST");
assert.equal(options.redirect, "error");
assert.equal(options.credentials, "omit");
assert.ok(options.signal instanceof AbortSignal);
assert.deepEqual(options.headers, {
  "Content-Type": "application/x-sentry-envelope",
});
const items = options.body.split("\n").map((line) => JSON.parse(line));
assert.equal(items.length, 3);
const [header, item, event] = items;
assert.match(event.event_id, /^[0-9a-f]{32}$/);
assert.ok(Number.isFinite(event.timestamp));
assert.ok(Number.isFinite(Date.parse(header.sent_at)));
assert.deepEqual(header, { event_id: event.event_id, sent_at: header.sent_at });
assert.deepEqual(item, { type: "event" });
assert.deepEqual(event, {
  event_id: event.event_id,
  timestamp: event.timestamp,
  level: "error",
  platform: "javascript",
  fingerprint: ["pgarbor-server", "api/teams", "route"],
  message: "PGArbor server error in api/teams route",
  tags: { surface: "api/teams", operation: "route" },
});
respond = () => {
  throw Error(dsn + secret);
};
await fault("/" + secret, secret);
assert.equal(calls.length, 2);
assert.equal(warnings.length, 6);
respond = () =>
  new Response(null, { status: 429, headers: { "Retry-After": "60" } });
await fault("/console", "render");
await fault("/api/auth", "route");
assert.equal(calls.length, 3);
assert.equal(warnings.length, 6);
assert.ok(!JSON.stringify(calls).includes(secret));
assert.ok(!JSON.stringify(warnings).includes(secret));
assert.ok(!JSON.stringify(warnings).includes(key));
console.log(
  "Next.js Sentry opt-in, envelope privacy, deduplication, network failure and rate limits passed",
);

respond = () => new Response(null, { status: 200 });
const output = [];
const log = console.log;
console.log = (line) => output.push(line);
try {
  await import("./sentry-test.mjs");
} finally {
  console.log = log;
}
assert.equal(calls.length, 4);
const drill = JSON.parse(calls.at(-1).options.body.split("\n")[2]);
assert.equal(drill.message, "PGArbor operator delivery test");
assert.equal(drill.tags.surface, "delivery-test");
assert.equal(output.length, 1);
assert.ok(output[0].endsWith(drill.event_id));
