// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { runCalendar, scenario } from "../lib/run-plan.ts";

const line = (teamId, entries) => ({
  teamId,
  sqlDays: entries.map(([day, runs]) => ({ day: "2028-02-" + day, runs })),
});
const month = {
  start: "2028-02-01T00:00:00.000000Z",
  end: "2028-02-10T12:00:00.000000Z",
  lines: [
    line("a", [
      ["02", 30],
      ["03", 6],
      ["10", 20],
    ]),
    line("b", [["09", 90]]),
    line("a", [
      ["03", 2],
      ["10", 3],
    ]),
  ],
};
const calendar = runCalendar(month, "a");
assert.equal(calendar.days, 29);
assert.equal(calendar.cutoff, 9.5);
assert.equal(calendar.sampleDays, 7);
assert.equal(calendar.rate, 2);
assert.deepEqual(calendar.actual, [0, 30, 8, 0, 0, 0, 0, 0, 0, 23]);
const plan = scenario(calendar, 4, 2, 67);
assert.equal(plan.used, 61);
assert.equal(plan.total, 103);
assert.equal(plan.overOn, "2028-02-12");
assert.equal(plan.planned.at(-1), plan.total);
assert.equal(scenario(calendar, 4, 2, 103).overOn, null);
assert.equal(scenario(calendar, 4, 2, null).overOn, null);
assert.equal(scenario(calendar, 4, 2, 61).overOn, "2028-02-10");
assert.equal(scenario(calendar, 4, 2, 60).overOn, null);
const first = runCalendar({ ...month, end: month.start, lines: [] }, "a");
assert.equal(first.rate, 0);
assert.equal(first.sampleDays, 0);
assert.equal(scenario(first, 0, 1, 0).overOn, "2028-02-02");
const last = runCalendar({ ...month, end: "2028-02-29T23:59:59.999999Z" }, "b");
assert.equal(last.rate, 0);
assert.deepEqual(scenario(last, 2, 700, 91).planned, [90, 92]);
assert.equal(scenario(last, 2, 700, 91).overOn, "2028-02-29");
console.log(
  "Team scopes, UTC month boundaries, idle days and cap crossings passed",
);
