// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import {
  chmod,
  mkdir,
  readFile,
  readdir,
  stat,
  writeFile,
} from "node:fs/promises";
import { join } from "node:path";
import { reconcile } from "./shadow.mjs";

export async function checkWarehouse(db, dir, closed, input, baseline) {
  const landing = join(dir, "landing");
  const key = join(dir, "key");
  const other = join(dir, "other");
  await mkdir(landing, { mode: 0o700 });
  for (const path of [key, other])
    await writeFile(path, randomBytes(32), { mode: 0o600 });
  const run = (keyFile = key) =>
    reconcile(closed, [input, "export", baseline, landing, keyFile]);
  await chmod(key, 0o644);
  await assert.rejects(run(), /private/);
  await chmod(key, 0o600);
  await assert.rejects(
    reconcile({ ...closed, ended: false }, [
      input,
      "export",
      baseline,
      landing,
      key,
    ]),
    /blockers/,
  );
  await assert.rejects(
    reconcile({ ...closed, prepared_exports: "555" }, [
      input,
      "export",
      baseline,
      landing,
      key,
    ]),
    /differs/,
  );
  assert.deepEqual(await readdir(landing), []);
  const race = await Promise.all([run(), run()]);
  assert.equal(race.filter((r) => r.created).length, 1);
  const { file } = race[0];
  assert.match(file, /^[a-f0-9]{64}-2020-02\.json$/);
  const path = join(landing, file);
  const body = await readFile(path, "utf8");
  const row = JSON.parse(body);
  assert.equal(body.trim().split("\n").length, 1);
  assert.equal((await stat(path)).mode & 0o777, 0o600);
  await checkReporting(db, row);
  assert.equal(row.account, file.slice(0, 64));
  assert.equal(row.cloudflare_credit_cents, "41");
  assert.equal(row.gross_cost_cents, "212");
  assert.equal(row.net_cost_cents, "171");
  assert.equal(row.margin_bps, "7495");
  assert.equal(row.billable, false);
  assert.equal(row.prepared_bytes, closed.prepared_bytes);
  assert.equal(row.sql_ms, "0");
  assert.equal(body.includes(closed.organization), false);
  assert.doesNotMatch(
    body,
    /sample-001|Provider includes backups|explanations|evidence|reference|organization/,
  );
  assert.equal((await run()).created, false);
  await assert.rejects(run(other), /Conflicting/);
  await writeFile(path, "conflict");
  await assert.rejects(run(), /Conflicting/);
  assert.equal(await readFile(path, "utf8"), "conflict");
  assert.deepEqual((await readdir(landing)).sort(), [".pgarbor-key-id", file]);
  console.log(
    "Private monthly export, key binding, concurrent retries and conflict rejection passed",
  );
}

// Exercise the portable view and rollup against the PostgreSQL fixture.
// The streaming source itself runs only in Databricks.
async function checkReporting(db, row) {
  const sql = await readFile(
    new URL("../ops/monthly.sql", import.meta.url),
    "utf8",
  );
  const schema = sql.match(/schema => '([^']+)'/)[1];
  assert.deepEqual(
    schema.split(", ").map((column) => column.split(" ")[0]),
    Object.keys(row),
  );
  await db.query(
    "CREATE TEMP TABLE pgarbor_monthly_raw (" +
      schema.replaceAll("STRING", "TEXT") +
      ")",
  );
  const insert = (values) =>
    db.query(
      "INSERT INTO pgarbor_monthly_raw SELECT * FROM json_populate_record(NULL::pgarbor_monthly_raw,$1)",
      [values],
    );
  await insert(row);
  const other = { ...row, account: "b".repeat(64) };
  await insert(other);
  await insert(other);
  await insert({ ...row, utc_month: "2020-03", billable: true });
  const [, view, exceptions, totals] = sql.split(";");
  await db.query(view.replace("CREATE OR REPLACE VIEW", "CREATE TEMP VIEW"));
  assert.deepEqual(
    (await db.query(exceptions)).rows.map((v) => v.window_status).sort(),
    ["duplicate", "duplicate", "invalid"],
  );
  assert.deepEqual((await db.query(totals)).rows, [
    {
      utc_month: row.utc_month,
      lookup_key: row.lookup_key,
      accounts: "1",
      gross_cost_cents: "212",
      net_cost_cents: "171",
      contribution_cents: "750",
      passing: "1",
    },
  ]);
}
