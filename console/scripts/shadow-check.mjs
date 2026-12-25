// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtemp, writeFile, stat, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { shadow, reconcile } from "./shadow.mjs";
import { ledger } from "./ledger.mjs";

export async function checkOpen(reader, report) {
  const { organization, month } = report;
  const evidence = {
    organization,
    month,
    reference: "sample-001",
    plan: "builder",
    term: "month",
    observed: {
      measured_attempt_ms: report.measured_attempt_ms,
      byte_seconds: "0",
      prepared_bytes: report.prepared_bytes,
    },
    cost_cents: {
      compute: "75",
      storage: "36",
      transfer: "16",
      shared: "35",
      support: "50",
    },
    explanations: {},
  };
  const dir = await mkdtemp(join(tmpdir(), "pga-month-"));
  const input = join(dir, "source.json"),
    output = join(dir, "closed.json");
  const save = () =>
    writeFile(input, JSON.stringify(evidence), { mode: 0o600 });
  try {
    await save();
    const result = JSON.parse(
      execFileSync(
        process.execPath,
        ["scripts/ledger.mjs", organization, month, input],
        {
          env: { PATH: process.env.PATH, PGARBOR_LEDGER_URL: reader },
          encoding: "utf8",
        },
      ),
    );
    assert.deepEqual(result.blockers, [
      "open_period",
      "unexplained_byte_seconds",
    ]);
    assert.equal(result.base.monthly_contribution_cents, "915");
    assert.equal(result.base.margin_bps, "7623");
    assert.equal(result.amount_due_cents, "0");
    assert.equal(result.billable, false);
    assert.equal(result.double_cost.meets_target, true);
    await assert.rejects(
      reconcile(report, [input, "close", output]),
      /blockers/,
    );
    for (const wrong of [
      { organization: "other" },
      { month: "2020-03" },
      { plan: "toString" },
      { term: "week" },
      { live: true },
      { observed: { ...evidence.observed, byte_seconds: 42 } },
      { cost_cents: { ...evidence.cost_cents, support: "-1" } },
    ])
      assert.throws(() => shadow(report, { ...evidence, ...wrong }));
    return evidence;
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
export async function checkShadow(db, evidence, historical) {
  const { organization } = historical;
  const dir = await mkdtemp(join(tmpdir(), "pga-close-"));
  const input = join(dir, "source.json"),
    output = join(dir, "closed.json");
  const save = () =>
    writeFile(input, JSON.stringify(evidence), { mode: 0o600 });
  try {
    evidence.month = historical.month;
    evidence.term = "year";
    evidence.observed = {
      measured_attempt_ms: "0",
      byte_seconds: "0",
      prepared_bytes: historical.prepared_bytes,
    };
    assert.deepEqual(shadow(historical, evidence).blockers, [
      "reconstructed_inputs",
    ]);
    // Replace the reconstructed flag inside the disposable rollback fixture only.
    await db.query(
      "UPDATE pga_events SET reconstructed=false WHERE at='2020-02-29 23:59:59+00'",
    );
    const closed = await ledger(db, organization, historical.month);
    evidence.observed.byte_seconds = "9007199254740993";
    assert.deepEqual(shadow(closed, evidence).blockers, [
      "unexplained_byte_seconds",
    ]);
    evidence.explanations.byte_seconds = "Provider includes backups";
    const annual = shadow(closed, evidence);
    assert.equal(annual.variance.byte_seconds, "9007199254740993");
    assert.equal(annual.base.monthly_contribution_cents, "750");
    assert.equal(annual.base.margin_bps, "7495");
    assert.equal(annual.estimated_monthly_fee_cents, "39");
    assert.equal(annual.lookup_key, "pgarbor_builder_v1_year");
    const team = {
      ...evidence,
      plan: "team",
      cost_cents: {
        compute: "200",
        storage: "90",
        transfer: "40",
        shared: "35",
        support: "150",
      },
    };
    assert.equal(shadow(closed, team).base.monthly_contribution_cents, "1812");
    assert.equal(
      shadow(closed, { ...team, term: "month" }).base
        .monthly_contribution_cents,
      "2251",
    );
    const below = shadow(closed, {
      ...team,
      cost_cents: { ...team.cost_cents, support: "271" },
    });
    // The annual margin rounds to 70.0% at one decimal but misses the target.
    assert.equal(below.base.margin_bps, "6998");
    assert.equal(below.base.meets_target, false);
    await save();
    const run = (mode) => reconcile(closed, [input, mode, output]);
    const race = await Promise.allSettled([run("close"), run("close")]);
    assert.equal(race.filter((r) => r.status === "fulfilled").length, 1);
    assert.equal(
      race.find((r) => r.status === "rejected").reason.code,
      "EEXIST",
    );
    assert.equal((await stat(output)).mode & 0o777, 0o600);
    assert.equal((await run("verify")).matched, true);
    evidence.cost_cents.support = "1200";
    const loss = shadow(closed, evidence);
    assert.equal(loss.base.meets_target, false);
    assert.equal(loss.base.monthly_contribution_cents, "-401");
    await save();
    await assert.rejects(run("verify"), /differs/);
    evidence.cost_cents.support = "50";
    await save();
    await db.query(
      "UPDATE pga_events SET at='2020-02-29 23:59:59+00' WHERE at='2020-03-01 00:00:00+00'",
    );
    const late = await ledger(db, organization, historical.month);
    assert.equal(late.prepared_exports, "2");
    await assert.rejects(
      reconcile(late, [input, "verify", output]),
      /blockers|differs/,
    );
    console.log(
      "Shadow pricing, cost stress, scoped evidence, concurrent close and late arrival passed",
    );
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
