// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { compareRows, columns } from "../lib/branch-compare.ts";
const result = (...rows) => ({
  columns: [{ name: "key" }, { name: "value" }],
  rows,
  total: rows.length,
});
const left = result(["a", null], ["a", null], ["b", ""]);
const right = result(["b", ""], ["a", "NULL"], ["a", null]);
assert.deepEqual(compareRows(left, right), {
  added: [["a", "NULL"]],
  removed: [["a", null]],
  unchanged: 2,
  changed: [],
});
assert.throws(() => compareRows(left, right, [0]), /unique/);
assert.throws(() => compareRows(left, right, [1]), /non-null/);
assert.throws(() => compareRows(left, { ...right, total: 101 }), /Incomplete/);
assert.throws(
  () => compareRows(left, { ...right, columns: [] }),
  /Column names/,
);
assert.throws(
  () => columns("main", { branch: "main", limited: true }),
  /complete/,
);
assert.throws(
  () => columns("main", { branch: "fork", limited: false }),
  /complete/,
);
const schema = (type) =>
  columns("main", {
    branch: "main",
    entries: [
      ["a.b", "c", type, "YES"],
      ["a", "b.c", "int", "NO"],
    ],
    limited: false,
  });
assert.equal(
  compareRows(schema("int"), schema("text"), [0, 1]).changed.length,
  1,
);
