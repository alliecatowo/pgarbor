// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { ledger } from "./ledger.mjs";
import { portfolio } from "./portfolio.mjs";
import { reconcile } from "./shadow.mjs";

export async function checkPortfolio(db, dir, first, second, month) {
  // Reuse the next month's export inside the rollback-only historical fixture.
  await db.query("SAVEPOINT portfolio");
  try {
    await db.query(`UPDATE pga_events SET organization_id='other', reconstructed=false,
      at='2020-02-29 22:00:00+00' WHERE at='2020-03-01 00:00:00+00'`);
    const other = await ledger(db, "other", month);
    const account = {
      organization: "other",
      evidence: join(dir, "other.json"),
      baseline: join(dir, "other-closed.json"),
    };
    await writeFile(
      account.evidence,
      JSON.stringify({
        ...second,
        organization: "other",
        term: "month",
        observed: { ...second.observed, prepared_bytes: other.prepared_bytes },
        reference: "sample-002",
      }),
      { mode: 0o600 },
    );
    await reconcile(other, [account.evidence, "close", account.baseline]);
    const manifest = {
      month,
      reference: "settlement-001",
      accounts: [first, account],
      cloudflare: {
        cost_cents: {
          compute: "0",
          storage: "116",
          transfer: "0",
          shared: "10",
        },
        applied_credit_cents: "111",
      },
    };
    const run = (overrides = {}) =>
      portfolio({ ...manifest, ...overrides }, ledger.bind(null, db));
    const result = await run();
    assert.equal(result.organizations, 2);
    assert.equal(result.billable, false);
    assert.equal(result.amount_due_cents, "0");
    assert.equal(result.monthly_revenue_cents, "3900");
    assert.equal(result.estimated_monthly_fee_cents, "173");
    // Individual display values round to 750 and 2251. Round once across both.
    assert.equal(result.base.monthly_contribution_cents, "3000");
    assert.equal(result.base.margin_bps, "7693");
    assert.equal(result.double_cost.margin_bps, "5828");
    assert.equal(result.cash.cloudflare_net_cents, "15");
    assert.equal(result.cash.allocated_monthly_cost_after_credit_cents, "616");
    assert.equal(JSON.stringify(result).includes("sample-002"), false);
    assert.deepEqual(await run({ accounts: [account, first] }), result);
    await assert.rejects(run({ accounts: [] }), /scope/);
    await assert.rejects(run({ accounts: [first, first] }), /Duplicate/);
    await assert.rejects(run({ accounts: [first] }), /storage/);
    await assert.rejects(
      run({ accounts: [first, { ...account, baseline: first.baseline }] }),
      /differs/,
    );
    for (const applied_credit_cents of ["110", "112"])
      await assert.rejects(
        run({ cloudflare: { ...manifest.cloudflare, applied_credit_cents } }),
        /applied_credit_cents/,
      );
    await assert.rejects(
      run({
        cloudflare: {
          ...manifest.cloudflare,
          cost_cents: {
            compute: "1",
            storage: "115",
            transfer: "0",
            shared: "10",
          },
        },
      }),
      /compute, storage/,
    );
    await db.query(
      "UPDATE pga_events SET payload_bytes=payload_bytes+1 WHERE organization_id='other' AND action='export'",
    );
    await assert.rejects(run(), /blockers/);
    console.log(
      "Portfolio allocation, mixed terms, weighted margin and settlement drift passed",
    );
  } finally {
    await db.query("ROLLBACK TO portfolio");
  }
}
