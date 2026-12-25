// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { Pool } from "pg";
import { checkOpen, checkShadow } from "./shadow-check.mjs";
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
    GRANT SELECT (organization_id,at,action,reconstructed,payload_bytes,ready_ms,attempt_ms)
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
  } finally {
    await db.query("ROLLBACK");
    db.release();
  }
  console.log(
    "Organization ledger, deduplicated retries, reader grants, historical migration and UTC cutoff passed",
  );
}
