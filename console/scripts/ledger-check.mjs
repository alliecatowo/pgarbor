// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { Pool } from "pg";
import { checkOpen, checkShadow } from "./shadow-check.mjs";
import { shadow } from "./shadow.mjs";
import { ledger } from "./ledger.mjs";
import { tasks } from "../worker/provision.mjs";

export async function checkAttempts(url, id) {
  const worker = new Pool({ connectionString: url });
  const bin = process.env.PGARBOR_BIN;
  try {
    process.env.PGARBOR_BIN = "/nonexistent/pgarbor";
    // Re-deliver the same failed attempt, then let the real queue publish.
    for (const attempts of [1, 1, 2])
      await assert.rejects(
        tasks(worker).provision(
          { id },
          { job: { id: "9000000", attempts, max_attempts: 3 } },
        ),
        /file creation or verification failed/,
      );
  } finally {
    process.env.PGARBOR_BIN = bin;
    await worker.end();
  }
}

export async function checkLedger(pool, organization, urls, id) {
  const month = new Date().toISOString().slice(0, 7);
  const report = await ledger(pool, organization, month);
  assert.equal(report.retained_files, "2");
  assert.equal(report.published, "2");
  assert.equal(report.failed_projects, "3");
  assert.equal(report.failed_attempts, "2");
  assert.equal(report.built_attempts, "2");
  assert.equal(report.reconstructed_inputs, "0");
  assert.equal(report.missing_sizes, "0");
  assert.equal(report.billable, false);
  assert.equal(
    BigInt(report.measured_attempt_ms),
    BigInt(report.published_build_ms) + BigInt(report.failed_attempt_ms),
  );
  const {
    rows: [expected],
  } = await pool.query(`
    SELECT count(*) AS n,sum(octet_length(p.image)) AS bytes FROM pga_events e
    JOIN pga_projects p ON p.id=e.project WHERE e.action='export'`);
  assert.ok(Number(expected.n) >= 3);
  assert.equal(report.prepared_exports, expected.n);
  assert.equal(report.prepared_bytes, expected.bytes);
  await assert.rejects(ledger(pool, "another", month), /No ledger evidence/);
  await assert.rejects(ledger(pool, organization, "2026-13"), /YYYY-MM/);

  const pass = crypto.randomUUID();
  await pool.query(`CREATE ROLE pga_reader LOGIN PASSWORD '${pass}';
    GRANT SELECT (organization_id,at,action,reconstructed,payload_bytes,ready_ms,attempt_ms,event_id,query_ms,query_start)
    ON public.pga_events TO pga_reader`);
  const url = new URL(urls.pgarbor_web);
  url.username = "pga_reader";
  url.password = pass;
  const output = JSON.parse(
    execFileSync(
      process.execPath,
      ["scripts/ledger.mjs", organization, month],
      {
        env: { PATH: process.env.PATH, PGARBOR_LEDGER_URL: url.href },
        encoding: "utf8",
      },
    ),
  );
  assert.equal(output.measured_attempt_ms, report.measured_attempt_ms);
  assert.equal(output.prepared_bytes, report.prepared_bytes);
  const evidence = await checkOpen(url.href, report);
  const db = await pool.connect();
  try {
    await db.query("BEGIN");
    await db.query("SET LOCAL TIME ZONE 'Pacific/Auckland'");
    // Emulate a pre-migration event. Re-apply twice with live events present.
    await db.query(`ALTER TABLE pga_events ALTER COLUMN organization_id DROP NOT NULL;
      ALTER TABLE pga_events DISABLE TRIGGER pga_attribute_event`);
    await db.query(
      `INSERT INTO pga_events(team,project,actor,action,at)
      SELECT team,id,'test','export',ts FROM pga_projects
      CROSS JOIN unnest(ARRAY['2020-02-29 23:59:59+00','2020-03-01 00:00:00+00']::timestamptz[]) ts WHERE id=$1`,
      [id],
    );
    const sql = (await readFile("migrations/008-ledger.sql", "utf8"))
      .replace(/^BEGIN;$/m, "")
      .replace(/^COMMIT;$/m, "");
    await db.query(sql);
    await db.query(sql);
    const historical = await ledger(db, organization, "2020-02");
    assert.equal(historical.ended, true);
    assert.equal(historical.prepared_exports, "1");
    assert.equal(historical.reconstructed_inputs, "1");
    assert.equal(
      (await ledger(db, organization, month)).reconstructed_inputs,
      "0",
    );
    await db.query(
      "UPDATE pga_projects SET image=decode('ff','hex') WHERE status='ready'",
    );
    assert.equal(
      (await ledger(db, organization, month)).prepared_bytes,
      report.prepared_bytes,
    );
    await checkShadow(db, evidence, historical);
    await checkSqlRuns(db, organization, id, evidence);
  } finally {
    await db.query("ROLLBACK");
    db.release();
  }
  console.log(
    "Organization ledger, deduplicated retries, reader grants, historical migration and UTC cutoff passed",
  );
}

async function checkSqlRuns(db, organization, id, evidence) {
  const month = "2021-01";
  const report = () => ledger(db, organization, month);
  const { rows: starts } = await db.query(
    `INSERT INTO pga_events(team,project,actor,action,at)
     SELECT team,id,'operator','query-started','2021-01-31 23:59:59+00'
     FROM pga_projects CROSS JOIN generate_series(1,2) WHERE id=$1 RETURNING event_id`,
    [id],
  );
  const finish = (start, action, ms, actor = "operator", failure = null) =>
    db.query(
      `INSERT INTO pga_events(team,project,actor,action,at,query_start,query_ms,query_failure)
     SELECT team,id,$2,$3,'2021-02-01 00:00:01+00',$4,$5,$6 FROM pga_projects WHERE id=$1`,
      [id, actor, action, start, ms, failure],
    );
  const first = starts[0].event_id;
  async function reject(run, code) {
    await db.query("SAVEPOINT invalid");
    await assert.rejects(run, { code });
    await db.query("ROLLBACK TO invalid");
  }
  await reject(() => finish(first, "query-finished", 1, "other"), "P0001");
  await reject(() => finish(first, "query-finished", null), "P0001");
  await reject(() => finish(first, "query-finished", -1), "23514");
  await reject(() => finish(first, "query-started", 5), "P0001");
  await reject(
    () => finish(first, "query-finished", 5, "operator", "busy"),
    "23514",
  );
  await reject(
    () => finish(first, "query-failed", 5, "operator", "private text"),
    "23514",
  );
  await reject(
    () => finish(null, "query-failed", null, "operator", "statement"),
    "23514",
  );
  await finish(starts[1].event_id, "query-failed", 17, "operator", "statement");
  await reject(() => finish(starts[1].event_id, "query-finished", 1), "23505");
  const input = {
    ...evidence,
    month,
    explanations: {},
    observed: {
      measured_attempt_ms: "0",
      byte_seconds: "0",
      prepared_bytes: "0",
      measured_sql_ms: "17",
    },
  };
  const pending = await report();
  assert.equal(pending.sql_runs, "2");
  assert.equal(pending.unmeasured_sql_runs, "1");
  assert.deepEqual(shadow(pending, input).blockers, ["unmeasured_sql_runs"]);
  await finish(first, "query-finished", 53);
  const complete = await report();
  assert.equal(complete.disconnected_sql_runs, undefined);
  assert.equal(complete.failed_sql_runs, "1");
  assert.equal(complete.failed_sql_ms, "17");
  assert.equal(complete.measured_sql_ms, "70");
  assert.deepEqual(shadow(complete, input).blockers, [
    "unexplained_measured_sql_ms",
  ]);
  input.observed.measured_sql_ms = "70";
  assert.deepEqual(shadow(complete, input).blockers, []);
  const extra = await db.query(
    `INSERT INTO pga_events(team,project,actor,action,at)
     SELECT team,id,'operator','query-started','2021-01-31 23:59:59+00'
     FROM pga_projects WHERE id=$1 RETURNING event_id`,
    [id],
  );
  const admission = extra.rows[0].event_id;
  await reject(
    () => finish(admission, "query-disconnected", 10, "other"),
    "P0001",
  );
  await reject(() => finish(null, "query-disconnected", null), "P0001");
  await finish(admission, "query-disconnected", 33);
  await reject(() => finish(admission, "query-finished", 34), "23505");
  const counted = await report();
  assert.equal(counted.sql_runs, "3");
  assert.equal(counted.failed_sql_runs, "1");
  assert.equal(counted.failed_sql_ms, "17");
  assert.equal(counted.disconnected_sql_runs, "1");
  assert.equal(counted.disconnected_sql_ms, "33");
  assert.equal(counted.measured_sql_ms, "103");
  assert.equal(counted.unmeasured_sql_runs, "0");
  assert.equal((await ledger(db, organization, "2021-02")).sql_runs, undefined);
  console.log(
    "SQL timing, missing outcomes, duplicate protection and admission-month reconciliation passed",
  );
}
