// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { usageScenario } from "../lib/usage-scenario.ts";

const data = {
  today: "2028-03-03",
  since: "2028-02-28",
  transfer_start: "2028-02-29",
  daily_limit: 120,
  requests: [
    { day: "2028-02-28", requests: 120, timed: 0, wall_ms: null },
    { day: "2028-02-29", requests: 50, timed: 50, wall_ms: 600 },
    { day: "2028-02-29", requests: 10, timed: 10, wall_ms: 200 },
    { day: "2028-03-01", requests: 120, timed: 120, wall_ms: 1000 },
    { day: "2028-03-03", requests: 25, timed: 0, wall_ms: null },
  ],
  samples: [{ peak_bytes: 2e6 }],
  storage: { total_bytes: 1e6, active_previews: 1 },
  transfers: [
    { day: "2028-02-29", bytes: 20e6 },
    { day: "2028-03-01", bytes: 10e6 },
    { day: "2028-03-03", bytes: 1e9 },
  ],
};
const report = usageScenario(data, 2);
assert.equal(report.days, 3);
assert.equal(report.trafficDays, 2);
assert.equal(report.peak, 240);
assert.equal(report.capped, 1);
assert.equal(report.over, 1);
assert.equal(report.projected, 3600);
assert.deepEqual(report.inputs, {
  members: "1",
  projects: "1",
  previews: "1",
  compute_hours: "0.01",
  storage_gb: "0.002",
  egress_gb: "0.3",
});
const partial = usageScenario(
  {
    ...data,
    requests: [
      ...data.requests,
      { day: "2028-03-02", requests: 1, timed: 0, wall_ms: null },
    ],
    transfer_start: data.today,
  },
  1,
);
assert.equal(partial.inputs.compute_hours, "");
assert.equal(partial.inputs.egress_gb, "");
const fresh = usageScenario(
  { ...data, since: data.today, storage: null, samples: [] },
  1,
);
assert.equal(fresh.projected, null);
assert.equal(fresh.inputs.storage_gb, "");
assert.equal(fresh.inputs.compute_hours, "");
assert.equal(usageScenario({ ...data, since: "2020-01-01" }, 1).days, 30);
console.log(
  "UTC coverage, leap day, incomplete timing, traffic scaling and retained peak passed",
);
