// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { probe, run } from "../free/compute/run.mjs";
import init, { exec, save_image } from "../../demo/web/pkg/pgarbor_wasm.js";
const engine = new WebAssembly.Module(
  readFileSync(
    new URL("../free/.wrangler/engine/engine.wasm", import.meta.url),
  ),
);
assert.equal(probe(engine), true);
await init({ module_or_path: engine });
assert(JSON.parse(exec("CREATE TABLE apples(id int)")).ok);
const original = save_image();
const query = (sql, save = false, bytes = original) =>
  run(engine, bytes, "main", sql, save);
const select = "SELECT id FROM apples";
const bound = (sql, params, save = false) =>
  run(engine, original, "main", sql, save, undefined, undefined, params);
const text = "O'Brien; $2 · 🌳";
assert.deepEqual(
  bound("SELECT $1::text, $2::text, '$1'", [text, null]).results[0].rows,
  [[text, null, "$1"]],
);
const added = bound(
  "INSERT INTO apples VALUES ($1::int) RETURNING id",
  ["27"],
  true,
);
assert.deepEqual(added.results[0].rows, [["27"]]);
assert.deepEqual(query(select, false, added.image).results[0].rows, [["27"]]);
assert.match(bound("SELECT $1::int", ["apple"], true).error, /22P02/);
assert.match(bound("SELECT 1; SELECT 2", [], true).error, /42601/);
assert.match(bound("SELECT $1::int", [], true).error, /08P01/);
console.log("Bound SQL round trip, persistence, parse and bind errors passed");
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

const change = (image, branch, operation) =>
  run(engine, image, branch, "", true, operation);
const snapshot = change(original, "main", { kind: "snapshot", name: "before" });
assert.equal(snapshot.directory[0].snapshots[0].label, "before");
const updated = query(write, true, snapshot.image);
const fork = change(updated.image, "main", { kind: "fork", name: "canary" });
assert.equal(fork.directory.find((b) => b.name === "canary").from, "main");
assert.deepEqual(fork.catalog, {
  branch: "canary",
  entries: [["apples", "id", "integer", "YES"]],
  limited: false,
});
const varied = run(
  engine,
  fork.image,
  "canary",
  'CREATE TABLE "Mixed.Table" ("key" int PRIMARY KEY, value text)',
  true,
);
const canary = run(engine, varied.image, "canary", "", false);
assert.equal(canary.catalog.branch, "canary");
assert.ok(
  canary.catalog.entries.some(
    ([table, col, , nullable]) =>
      table === "Mixed.Table" && col === "key" && nullable === "NO",
  ),
);
assert.deepEqual(run(engine, varied.image, "main", "", false).catalog.entries, [
  ["apples", "id", "integer", "YES"],
]);
assert.equal(
  run(engine, varied.image, "unknown", "", false).catalog,
  undefined,
);
console.log(
  "Hosted catalogs follow saved branches and preserve quoted names and nullability",
);
const recovered = change(fork.image, "main", {
  kind: "restore",
  name: "rollback",
  label: "before",
});
assert.deepEqual(
  run(engine, recovered.image, "rollback", select, false).results[0].rows,
  [],
);
assert.deepEqual(
  run(engine, recovered.image, "canary", select, false).results[0].rows,
  [["31"]],
);
assert.equal(
  change(recovered.image, "main", { kind: "fork", name: "canary" }).image,
  undefined,
);
assert.equal(
  change(recovered.image, "main", {
    kind: "restore",
    name: "lost",
    label: "missing",
  }).image,
  undefined,
);
console.log(
  "Hosted branch creation, snapshot restore and duplicate rejection passed",
);

const migrate = (...files) =>
  run(engine, original, "main", "", true, undefined, files);
const tested = migrate(
  "INSERT INTO apples VALUES (21); -- done",
  "UPDATE apples SET id=id+1",
);
assert.equal(tested.steps.length, 2);
assert.match(tested.steps[1][0], /UPDATE/);
assert.deepEqual(query(select, false, tested.image).results[0].rows, [["22"]]);
for (const files of [
  [write, "SELECT * FROM missing"],
  ["BEGIN", "COMMIT"],
  [select + "; ", "select 1;".repeat(16)],
  [write, "-- empty"],
]) {
  const bad = migrate(...files);
  assert.match(bad.error, /File [12]/);
  assert.equal(bad.image, undefined);
}
assert.deepEqual(query(select).results[0].rows, []);
console.log(
  "Ordered file boundaries, transaction isolation, failed batches and candidate image passed",
);
const ticketFiles = ["001-events.sql", "002-tickets.sql"].map((name) =>
  readFileSync(new URL("../examples/" + name, import.meta.url), "utf8"),
);
const reversed = migrate(...[...ticketFiles].reverse());
assert.match(reversed.error, /File 1/);
assert.equal(reversed.image, undefined);
const ticketPreview = migrate(...ticketFiles);
assert.deepEqual(
  query(
    "SELECT e.name, count(*), sum(t.price_usd) FROM arbor_events e JOIN arbor_tickets t ON t.event_id=e.id GROUP BY e.name",
    false,
    ticketPreview.image,
  ).results[0].rows,
  [["Moonlight Sessions", "3", "85"]],
);
assert.match(query("SELECT * FROM arbor_events").error, /42P01/);
console.log("Ticketing example order, revenue and source isolation passed");
const refund = readFileSync(
  new URL("../examples/003-refunds.sql", import.meta.url),
  "utf8",
);
const refunded = run(engine, ticketPreview.image, "main", "", true, undefined, [
  refund,
]);
assert.equal(refunded.error, undefined);
const netSales = `SELECT count(*) AS tickets, sum(t.price_usd) AS net_usd
FROM arbor_tickets t
LEFT JOIN arbor_refunds r ON r.ticket_id = t.id
WHERE r.ticket_id IS NULL`;
assert.deepEqual(query(netSales, false, refunded.image).results[0].rows, [
  ["2", "60"],
]);
assert.match(
  query("SELECT * FROM arbor_refunds", false, ticketPreview.image).error,
  /42P01/,
);
assert.match(
  query("INSERT INTO arbor_refunds VALUES (101, 'Again')", true, refunded.image)
    .error,
  /23505/,
);
assert.match(
  query(
    "INSERT INTO arbor_refunds VALUES (999, 'Unknown')",
    true,
    refunded.image,
  ).error,
  /23503/,
);
console.log(
  "Ticket refund totals, duplicate protection, foreign key and preview isolation passed",
);
