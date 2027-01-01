// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import {
  connectionActivity,
  healthSignals,
  inCondition,
  incidentReport,
  matchesRequest,
  summarize,
  trends,
} from "../lib/activity-trends.ts";
const midnight = Date.UTC(2028, 2, 1) / 1000;
const event = (offset, outcome = "ok", elapsed = 0, cpuMs = null) => ({
  started: midnight + offset,
  outcome,
  elapsed,
  cpuMs,
});
const sample = [
  event(-3301, "failed", 99999, 555),
  event(-3300, "unavailable", 20, 0),
  event(-299, "pending", null),
  event(-1, "ok", 30, 3),
  event(0, "conflict", 40, 2),
  event(1, "failed", 41, 2),
  event(2, "ok", null),
];
const series = trends(sample, midnight + 2, "hour", "p95");
assert.equal(series.buckets.length, 12);
assert.equal(series.buckets[0].p95, 20);
assert.equal(series.buckets[0].cpu, 0);
assert.equal(series.buckets[1].cpu, null);
assert.equal(series.buckets[1].rate, null);
assert.equal(series.buckets.at(-2).rate, 0);
assert.equal(series.buckets.at(-1).rate, 200 / 3);
assert.equal(series.buckets.at(-1).cpu, 4);
assert.equal(series.peak.value, 41);
assert.equal(
  trends(sample, midnight + 2, "hour", "rate").peak.time,
  midnight - 3300,
);
assert.equal(
  trends(sample, midnight + 2, "week", "requests").buckets.at(-2).requests,
  4,
);
assert.equal(
  trends([event(-1), event(0)], midnight, "day", "requests").peak.time,
  midnight,
);
assert.equal(
  trends([event(0, "pending", null)], midnight, "day", "rate").peak,
  undefined,
);
assert.equal(
  summarize(Array.from({ length: 20 }, (_, i) => event(0, "ok", 20 - i))).p95,
  19,
);
console.log(
  "UTC rollover, nearest rank, pending outcomes, peak ties and missing CPU coverage passed",
);
const privateEvent = {
  ...event(1, "conflict", 0),
  requestId: "req",
  operation: "save",
  source: "console",
  editor: "private",
  team: "private",
  branch: "private",
  preview: "private",
  repository: "private",
  github: { run: "55", attempt: "2", revision: 17 },
  client: "private",
  rows: 999,
};
assert.deepEqual(incidentReport(midnight, [privateEvent]), {
  format: "pgarbor-incident-v1",
  observedAt: "2028-03-01T00:00:00.000Z",
  events: [
    {
      startedAt: "2028-03-01T00:00:01.000Z",
      operation: "save",
      requestId: "req",
      source: "team",
      outcome: "conflict",
      elapsedMs: 0,
      cpuMs: null,
    },
  ],
});

const workflow = {
  repository: "Studio/web",
  github: { run: "9007199254740993", attempt: "2", revision: 4 },
};
const runUrl = "https://github.com/studio/web/actions/runs/9007199254740993";
for (const text of [
  runUrl,
  runUrl + "/",
  runUrl + "?attempt=all",
  runUrl + "/attempts/2",
  "run:9007199254740993",
])
  assert.equal(matchesRequest(workflow, text), true);
for (const text of [
  runUrl + "/attempts/1",
  runUrl + "0",
  runUrl.replace("studio", "other"),
  "run:900719925474099",
])
  assert.equal(matchesRequest(workflow, text), false);
assert.equal(matchesRequest({ repository: "Studio/web" }, runUrl), false);
assert.equal(matchesRequest({ requestId: "abc123" }, " ABC "), true);

const signals = (items) =>
  healthSignals(items, midnight).map((x) => x.condition);
assert.deepEqual(
  signals([
    event(-60, "pending"),
    event(-900, "unavailable"),
    event(-1, "conflict"),
  ]),
  [],
);
assert.deepEqual(signals([event(-61, "pending")]), ["interrupted"]);
assert.deepEqual(signals(Array(3).fill(event(-1, "conflict"))), ["conflict"]);
assert.deepEqual(signals(Array(5).fill(event(-1, "failed"))), ["failed"]);
assert.deepEqual(signals(Array(4).fill(event(-1, "ok", 2001))), []);
assert.deepEqual(signals(Array(5).fill(event(-1, "ok", 2000))), []);
assert.deepEqual(signals(Array(5).fill(event(-1, "ok", 2001))), ["slow"]);
assert.equal(inCondition(event(-900, "failed"), midnight, "failed"), false);

const apps = connectionActivity([
  { ...event(0, "pending", null), source: "api", client: "same-id-1" },
  { ...event(1, "ok", 12), source: "api", client: "same-id-1" },
  {
    ...event(2, "failed", 4),
    source: "api",
    client: "same-id-2",
    preview: "pr-3",
    repository: "shop/web",
  },
  { ...event(3, "failed", 1), source: "github", client: "same-id-1" },
  { ...event(4, "ok", 9), source: "api" },
]);
assert.deepEqual(
  apps.map(({ id, target, requests, failed, completed, p95 }) => [
    id,
    target,
    requests,
    failed,
    completed,
    p95,
  ]),
  [
    ["same-id-2", "Preview · shop/web · pr-3", 1, 1, 1, 4],
    ["same-id-1", "Project", 2, 0, 1, 12],
  ],
);
