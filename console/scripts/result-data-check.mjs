// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { exportRows, orderedRows } from "../lib/result-data.ts";
const rows = [
  [null],
  [".9"],
  ["90E-2"],
  ["9007199254740993"],
  ["-1.2"],
  ["-10"],
  ["0"],
  ["9007199254740992"],
  ["1e400"],
  ["1e-400"],
];
const sorted = (direction) =>
  orderedRows(rows, { index: 0, direction }).map((v) => v.i);
assert.deepEqual(sorted("ascending"), [5, 4, 6, 9, 1, 2, 7, 3, 8, 0]);
assert.deepEqual(sorted("descending"), [8, 3, 7, 1, 2, 9, 6, 4, 5, 0]);
assert.equal(rows[0][0], null);
const result = {
  columns: [{ name: "=1+2" }, { name: "omit" }, { name: "=1+2" }],
  rows: [
    [null, "private", ""],
    ['a,"b"\nc', "private", " @formula"],
    ["-4", "private", "＝1"],
  ],
  tag: "SELECT 4",
  total: 4,
};
const data = JSON.parse(
  exportRows(result, result.rows.slice(0, 1), [0, 2], "json"),
);
assert.deepEqual(data, {
  columns: [{ name: "=1+2" }, { name: "=1+2" }],
  rows: [[null, ""]],
  tag: "SELECT 4",
  total: 4,
  loaded: 3,
  exported: 1,
});
const csv = exportRows(result, result.rows, [0, 2], "csv");
assert.equal(
  csv,
  `"'=1+2","'=1+2"\r\n,""\r\n"a,""b""\nc","' @formula"\r\n"-4","'＝1"\r\n`,
);
console.log(
  "Exact numeric ordering, duplicate columns, nulls, CSV quoting and column exclusion passed",
);
