// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { hostedShadow } from "./hosted-shadow.mjs";

const evidence = {
  reference: "example",
  month: "2026-01",
  plan: "builder",
  term: "month",
  report_id: "meter_" + "a".repeat(32),
  observed: { requests: "62", sql_cpu_ms: "310", response_bytes: "465" },
  cost_cents: {
    compute: "75",
    storage: "36",
    transfer: "16",
    shared: "35",
    support: "50",
  },
  cloudflare: {
    cost_cents: { compute: "75", storage: "36", transfer: "0", shared: "0" },
    applied_credit_cents: "30",
  },
};
const header =
  "day_utc,requests,project,preview,migration,github,editor,review,unclassified,storage_samples,mean_image_bytes,peak_image_bytes,timed_requests,sql_cpu_ms,sql_wall_ms,report_id,transfer_full_day,sql_response_bytes,file_response_bytes,backup_response_bytes,monitor_response_bytes,api_response_bytes";
const csv = (start) =>
  [
    header,
    ...Array.from(
      { length: 31 },
      (_, i) =>
        new Date(Date.UTC(2026, 0, start + i)).toISOString().slice(0, 10) +
        ",2,1,1,0,0,0,0,0,24,1234,2000,2,10,12," +
        evidence.report_id +
        ",1,1,2,3,4,5",
    ),
  ].join("\r\n");
const first = csv(1),
  second = csv(2);
const report = (files, patch = {}) =>
  hostedShadow({ ...evidence, ...patch }, files, Date.UTC(2026, 1, 3));
const good = report([first, second, second]);
assert.equal(good.coverage.days, 31);
assert.equal(good.coverage.response_bytes, "465");
assert.equal(good.coverage.transfer_full_days, 31);
assert.deepEqual(
  report([first, second], {
    observed: { ...evidence.observed, response_bytes: "464" },
  }).blockers,
  ["transfer_variance"],
);
assert.deepEqual(
  report([first.replace(",1,1,2,3,4,5", ",0,1,2,3,4,5"), second]).blockers,
  ["incomplete_transfer_days"],
);
const legacy = [first, second].map((csv) =>
  csv
    .split("\r\n")
    .map((line) => line.split(",").slice(0, 16).join(","))
    .join("\r\n"),
);
assert.deepEqual(
  report(legacy, { observed: { requests: "62", sql_cpu_ms: "310" } }).blockers,
  ["incomplete_transfer_days", "missing_transfer_observation"],
);
assert.throws(() =>
  report([first.replace(",1,1,2,3,4,5", ",1,1,2,3,4,-5"), second]),
);
assert.equal(good.coverage.requests, 62);
assert.equal(good.coverage.sql_cpu_ms, 310);
assert.equal(good.base.margin_bps, "7623");
assert.equal(good.amount_due_cents, "0");
assert.equal(good.billable, false);
assert.deepEqual(good.blockers, []);
assert.equal(good.cash.allocated_monthly_cost_after_credit_cents, "182");
assert.deepEqual(
  report([first, second], {
    cloudflare: { ...evidence.cloudflare, applied_credit_cents: "0" },
  }).base,
  good.base,
);
assert.equal(report([first, second], { term: "year" }).base.margin_bps, "7495");
assert.throws(
  () =>
    report([first, second], {
      cloudflare: { ...evidence.cloudflare, applied_credit_cents: "112" },
    }),
  /Credit/,
);
assert.throws(
  () => report([first, second.replace("10,12", "9,12")]),
  /Overlapping/,
);
assert.throws(
  () => report([first, second.replace(evidence.report_id, "other")]),
  /account/,
);
assert.throws(() => report([first.replace("2,1,1", "2,0,1")]), /breakdown/);
assert(report([first]).blockers.includes("missing_days"));
const partial = report([
  first.replace("24,1234,2000,2,10,12", "23,1234,2000,0,,"),
  second,
]);
assert.deepEqual(partial.blockers, [
  "missing_sql_timing",
  "incomplete_storage_sampling",
  "cpu_variance",
]);
assert.deepEqual(
  report([first, second], {
    observed: { requests: "63", sql_cpu_ms: "310", response_bytes: "465" },
  }).blockers,
  ["request_variance"],
);
assert(
  hostedShadow(evidence, [first], Date.UTC(2026, 0, 31)).blockers.includes(
    "open_period",
  ),
);
console.log(
  "Hosted shadow pricing, credits, variance, missing samples, account boundaries and overlap passed",
);

const { checkHostedPortfolio } = await import("./hosted-portfolio-check.mjs");
await checkHostedPortfolio(evidence, [first, second]);
