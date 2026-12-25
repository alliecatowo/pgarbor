// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFileSync, writeFileSync } from "node:fs";
import assert from "node:assert/strict";
import { level } from "../lib/limits.ts";

const source = JSON.parse(readFileSync("../cloud/plans.json", "utf8"));
const fields = [
  "month",
  "year",
  "projects",
  "members",
  "previews",
  "compute_hours",
  "storage_gb",
  "egress_gb",
  "retention_days",
];
const plans = {};
for (const key of ["builder", "team"]) {
  plans[key] = Object.fromEntries(
    fields.map((field) => {
      const value = source[key][field];
      assert(Number.isSafeInteger(value) && value > 0);
      return [field, value];
    }),
  );
}
const file = "lib/plans.json";
if (process.argv[2] === "--generate")
  writeFileSync(file, JSON.stringify(plans, null, 2) + "\n");
assert.deepEqual(
  JSON.parse(readFileSync(file, "utf8")),
  plans,
  "Refresh public prices with node scripts/catalog.mjs --generate",
);
assert.deepEqual(
  [null, 0, 79.99, 80, 100, 100.01].map((x) => level(x, 100)),
  ["Unknown", "Available", "Available", "Near limit", "At limit", "Over limit"],
);
