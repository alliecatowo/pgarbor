// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { mkdtemp, rm, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { hostedPortfolio } from "./hosted-portfolio.mjs";
import { costHeadroom, project } from "./shadow.mjs";

export async function checkHostedPortfolio(sample, files) {
  const dir = await mkdtemp(join(tmpdir(), "pgarbor-costs-"));
  try {
    const save = (name, object) =>
      writeFile(join(dir, name), JSON.stringify(object));
    const manifest = join(dir, "statement.json"),
      closed = join(dir, "closed.json");
    const now = Date.UTC(2026, 1, 4);
    const run = (mode) =>
      hostedPortfolio(
        manifest,
        mode,
        mode === "close" || mode === "verify" ? closed : undefined,
        now,
      );
    const accounts = [];
    const statement = {
      reference: "example-batch",
      month: sample.month,
      accounts,
      cost_cents: {
        compute: "225",
        storage: "108",
        transfer: "48",
        shared: "105",
        support: "150",
      },
      cloudflare: {
        cost_cents: {
          compute: "225",
          storage: "108",
          transfer: "0",
          shared: "0",
        },
        applied_credit_cents: "90",
      },
    };
    for (const [key, plan, term] of [
      ["a", "builder", "month"],
      ["b", "team", "year"],
      ["c", "free", null],
    ]) {
      const report_id = "meter_" + key.repeat(32);
      const evidence = key + ".json",
        usage = [key + "1.csv", key + "2.csv"];
      await save(evidence, {
        ...sample,
        plan,
        term,
        report_id,
        reference: "private-" + key,
      });
      for (const [index, file] of files.entries())
        await writeFile(
          join(dir, usage[index]),
          file.replaceAll(sample.report_id, report_id),
        );
      accounts.push({ evidence, usage });
    }
    const put = (patch) => save("statement.json", { ...statement, ...patch });
    await put({});
    const result = await run("close");
    assert.equal((await stat(closed)).mode & 0o777, 0o600);
    assert.equal(result.billable, false);
    assert.equal(result.amount_due_cents, "0");
    assert.equal(result.monthly_revenue_cents, "3617");
    assert.equal(result.allocated_monthly_cost_cents, "636");
    assert.equal(result.cash.allocated_monthly_cost_after_credit_cents, "546");
    assert.equal(result.mix.free.monthly_revenue_cents, "0");
    assert.equal(result.mix.free.estimated_monthly_fee_cents, "0");
    assert.equal(result.mix.free.base.monthly_contribution_cents, "-212");
    assert.equal(result.mix.team.annual_subscriptions, 1);
    assert.equal(result.meets_margin_targets, true);
    assert.equal(result.monthly_cost_headroom_cents, "186");
    assert.doesNotMatch(JSON.stringify(result), /meter_|private-|\.csv/);
    await assert.rejects(run("close"), { code: "EEXIST" });
    await put({ accounts: [...accounts].reverse() });
    await run("verify");
    await writeFile(
      join(dir, "a1.csv"),
      files[0].replace("24,1234", "24,1235"),
    );
    await assert.rejects(run("verify"), /Baseline differs/);
    await writeFile(join(dir, "a1.csv"), files[0]);
    await put({ accounts: [accounts[0], accounts[0]] });
    await assert.rejects(run(), /Duplicate/);
    await put({
      cost_cents: { ...statement.cost_cents, shared: "104", support: "151" },
    });
    await assert.rejects(run(), /shared, support/);
    await put({ month: "2025-12" });
    await assert.rejects(run(), /month/);
    await put({
      cloudflare: { ...statement.cloudflare, applied_credit_cents: "91" },
    });
    await assert.rejects(run(), /applied_credit/);
    await put({
      cloudflare: {
        ...statement.cloudflare,
        cost_cents: {
          ...statement.cloudflare.cost_cents,
          storage: "107",
          transfer: "1",
        },
      },
    });
    await assert.rejects(run(), /storage, transfer/);
    await put({ accounts: [{ ...accounts[0], usage: ["a1.csv"] }] });
    await assert.rejects(run(), /missing_days/);
    await put({
      accounts: [accounts[2]],
      cloudflare: sample.cloudflare,
      cost_cents: sample.cost_cents,
    });
    const free = await run();
    assert.equal(free.base.margin_bps, null);
    assert.equal(free.monthly_cost_headroom_cents, null);
    assert.equal(free.meets_margin_targets, false);
    const cli = spawnSync(
      process.execPath,
      [
        fileURLToPath(new URL("./hosted-portfolio.mjs", import.meta.url)),
        manifest,
        "gate",
      ],
      { encoding: "utf8" },
    );
    assert.equal(cli.status, 1);
    assert.equal(JSON.parse(cli.stdout).billable, false);
    // Test both sides of the exact whole-cent limit for each proposed price.
    for (const plan of ["builder", "team"])
      for (const term of ["month", "year"]) {
        const paid = { ...sample, plan, term };
        const additional = BigInt(costHeadroom([paid]));
        for (const extra of [0n, 1n]) {
          const account = {
            ...paid,
            cost_cents: {
              ...paid.cost_cents,
              support: String(
                BigInt(sample.cost_cents.support) + additional + extra,
              ),
            },
          };
          const projected = project([account]);
          assert.equal(
            projected.base.meets_target && projected.double_cost.meets_target,
            extra === 0n,
          );
          assert.equal(costHeadroom([account]), String(-extra));
        }
      }
    console.log(
      "Hosted portfolio free subsidy, terms, margin boundaries, statement reconciliation, gate and baseline drift passed",
    );
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
