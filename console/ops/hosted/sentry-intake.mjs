// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Loaded only by the isolated test overlay.
import assert from "node:assert/strict";
const send = globalThis.fetch;
globalThis.fetch = async (url, opts) => {
  const target = new URL(url);
  assert.equal(target.origin, "https://o123.ingest.us.sentry.io");
  assert.equal(target.pathname, "/api/456/envelope/");
  assert.equal(opts.redirect, "error");
  assert.equal(opts.headers["Content-Type"], "application/x-sentry-envelope");
  const [header, item, event] = opts.body.split("\n").map((s) => JSON.parse(s));
  assert.equal(item.type, "event");
  assert.equal(event.event_id, header.event_id);
  if (process.env.DRILL_CHECK === "1") {
    assert.deepEqual(event.tags, { rule: "PGArborDeliveryTest" });
    return new Response(null, { status: 200 });
  }
  return send("http://receiver:8000/alerts", {
    ...opts,
    body: JSON.stringify(event),
  });
};
