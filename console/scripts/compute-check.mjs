// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { run } from "../free/compute/run.mjs";
import init, { exec, save_image } from "../../demo/web/pkg/pgarbor_wasm.js";
const engine = new WebAssembly.Module(
  readFileSync(
    new URL("../free/.wrangler/engine/engine.wasm", import.meta.url),
  ),
);
await init({ module_or_path: engine });
assert(JSON.parse(exec("CREATE TABLE apples(id int)")).ok);
const original = save_image();
const query = (sql, save = false, bytes = original) =>
  run(engine, bytes, "main", sql, save);
const select = "SELECT id FROM apples";
const write = "INSERT INTO apples VALUES (31); " + select;
assert.equal(query(write).image, null);
assert.deepEqual(query(select).results[0].rows, []);
const saved = query(write, true);
assert.deepEqual(query(select, false, saved.image).results[0].rows, [["31"]]);
assert.deepEqual(query(select).results[0].rows, []);
assert.match(query("BEGIN", true).error, /transaction/);
assert.match(query("SELECT 1;".repeat(17), true).error, /16/);
assert.equal(
  query("SELECT * FROM generate_series(1,120)").results[0].rows.length,
  100,
);
assert.equal(
  query("INSERT INTO apples VALUES (2); SELECT * FROM missing", true).image,
  undefined,
);
console.log(
  "Fresh SQL instances, atomic batches, row and statement limits passed",
);
