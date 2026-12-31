// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { db, env } from "./cloud-test-db.mjs";
import { sampleServices, serviceStatus } from "../free/status.mjs";
import { validate, summarize } from "../lib/service-status.ts";
import worker from "../free/worker.mjs";
const gateway = {
  ...env,
  GATEWAY: "test",
  AUTH_SECRET: "test",
  ORIGIN: "https://example.invalid",
  COMPUTE: { probe: () => true },
};
const get = (headers = {}) =>
  worker.fetch(
    new Request(gateway.ORIGIN + "/api/free/status", { headers }),
    gateway,
  );
assert.equal((await get()).status, 404);
const read = async () =>
  validate(await (await get({ "x-pgarbor-gateway": "test" })).json());
assert.equal(summarize(await read(), "console").state, "Unknown");
db.exec("INSERT INTO service_check VALUES(0,1,1,1)");
await sampleServices(gateway, async (url, options) => {
  assert.equal(options.headers, undefined);
  assert.equal(options.redirect, "manual");
  return url.endsWith("/console")
    ? new Response("<title>Console · PGArbor</title>")
    : Response.json({ github: false });
});
const healthy = await read();
assert.equal(healthy.samples.length, 1);
assert.equal(summarize(healthy, "gateway").state, "Passed");
assert.equal(
  summarize({ ...healthy, now: healthy.now + 901 }, "gateway").state,
  "Unknown",
);
assert.equal(db.prepare("SELECT COUNT(*) n FROM service_check").get().n, 1);
db.exec("UPDATE service_check SET checked=checked-7200");
await sampleServices(
  {
    ...gateway,
    COMPUTE: {
      probe() {
        throw Error("private");
      },
    },
  },
  async (url) => {
    if (url.endsWith("/console")) return new Response("wrong content");
    return new Response("private", { status: 503 });
  },
);
const report = await (await serviceStatus(env.DB)).json();
assert(!JSON.stringify(report).includes("private"));
for (const key of ["console", "gateway", "compute"]) {
  const data = summarize(validate(report), key);
  assert.equal(data.state, "Failed");
  assert.equal(data.hours[23].failed, 1);
  assert.equal(data.hours[22].count, 0);
  assert.equal(data.failures.length, 1);
}
assert.throws(() =>
  validate({ ...report, samples: [{ checked: report.now }] }),
);
console.log(
  "Status sampling, gateway boundary, pruning, stale and failed checks passed",
);
db.exec("DELETE FROM service_check");
await sampleServices(
  gateway,
  async () =>
    new Response("<title>Console · PGArbor</title>", {
      status: 302,
      headers: { location: "https://example.invalid/console" },
    }),
);
const redirected = await read();
assert.equal(redirected.samples[0].console, 0);
assert.equal(redirected.samples[0].gateway, 0);
assert.equal(redirected.samples[0].compute, 1);

const { inspect } = await import("./public-health.mjs");
const probe = async (data, clock = data.now) => {
  const checks = await inspect(async (url, options) => {
    assert.equal(options.redirect, "manual");
    if (url.endsWith("/console"))
      return new Response("<title>Console · PGArbor</title>");
    if (url.endsWith("/providers")) return Response.json({ github: false });
    if (url.endsWith("/free/status")) return Response.json(data);
    return new Response("Reading the checks");
  }, clock);
  return checks.map((r) => r.reason).filter(Boolean);
};
assert.deepEqual(await probe(healthy), []);
assert.deepEqual(await probe(healthy, healthy.now + 3600), [
  "report clock differs by over two minutes",
]);
assert.match(
  (await probe({ ...healthy, now: healthy.now + 920 }))[0],
  /compute unknown/,
);
assert.match((await probe(redirected))[0], /gateway failed/);
assert.deepEqual(await probe({ ...healthy, samples: [] }), ["missing sample"]);
assert.equal(
  (
    await inspect(async () => {
      throw Error("private");
    })
  ).filter((r) => r.reason === "request failed").length,
  4,
);
console.log(
  "External checks reject frozen clocks, stale or failed checks and unavailable endpoints",
);
