// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { readFile, mkdtemp, rm, stat, writeFile } from "node:fs/promises";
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
    const automatic = {
      allocation_policy: "usage-v1",
      accounts: await Promise.all(
        accounts.map(async ({ evidence, usage }) => {
          const { reference, report_id, plan, term, observed, cost_cents } =
            JSON.parse(await readFile(join(dir, evidence), "utf8"));
          return {
            reference,
            report_id,
            plan,
            term,
            observed,
            support_cents: cost_cents.support,
            usage,
          };
        }),
      ),
    };
    await put(automatic);
    const equal = await run();
    assert.equal(equal.sensitivity.additional_free_at_mean_cost, "0");
    assert.equal(equal.sensitivity.conversions_at_fixed_cost.builder.month, 0);
    const allFree = automatic.accounts.map((row) => ({
      ...row,
      plan: "free",
      term: null,
    }));
    await put({ ...automatic, accounts: allFree });
    const noRevenue = await run();
    assert.equal(noRevenue.sensitivity.additional_free_at_mean_cost, null);
    assert.deepEqual(noRevenue.sensitivity.conversions_at_fixed_cost, {
      builder: { month: 3, year: 3 },
      team: { month: 1, year: 2 },
    });
    assert.equal(noRevenue.meets_margin_targets, false);
    await put({
      ...automatic,
      accounts: allFree,
      cost_cents: { ...statement.cost_cents, shared: "5000" },
    });
    assert.equal(
      (await run()).sensitivity.conversions_at_fixed_cost.team.month,
      null,
    );
    await put(automatic);
    assert.deepEqual(equal.base, result.base);
    assert.deepEqual(equal.double_cost, result.double_cost);
    assert.deepEqual(equal.cash, result.cash);
    assert.deepEqual(equal.mix.free.cost_cents, sample.cost_cents);
    assert.doesNotMatch(JSON.stringify(equal), /meter_|private-|\.csv/);
    await assert.rejects(run("verify"), /Baseline differs/);
    await put({ ...automatic, allocation_policy: "usage-v2" });
    await assert.rejects(run(), /Unexpected/);
    await put({
      ...automatic,
      accounts: [
        {
          ...automatic.accounts[0],
          observed: { ...sample.observed, requests: "61" },
        },
      ],
    });
    await assert.rejects(run(), /request_variance/);
    await put({
      ...automatic,
      cost_cents: { ...statement.cost_cents, support: "151" },
    });
    await assert.rejects(run(), /support/);
    await put({
      ...automatic,
      cloudflare: { ...statement.cloudflare, applied_credit_cents: "334" },
    });
    await assert.rejects(run(), /Credit exceeds/);
    await put({
      ...automatic,
      cost_cents: { ...statement.cost_cents, compute: "224" },
    });
    await assert.rejects(run(), /Cloudflare exceeds/);

    // C uses twice the CPU, half the storage and no transfer. A and B tie.
    const c = automatic.accounts[2];
    c.observed = { ...c.observed, sql_cpu_ms: "620", response_bytes: "0" };
    for (const file of c.usage) {
      const path = join(dir, file);
      await writeFile(
        path,
        (await readFile(path, "utf8"))
          .replaceAll("24,1234,2000,2,10,12", "24,617,2000,2,20,22")
          .replaceAll(",1,1,2,3,4,5", ",1,0,0,0,0,0"),
      );
    }
    const uneven = {
      ...automatic,
      cost_cents: {
        compute: "8",
        storage: "5",
        transfer: "3",
        shared: "2",
        support: "150",
      },
      cloudflare: {
        cost_cents: { compute: "4", storage: "5", transfer: "1", shared: "0" },
        applied_credit_cents: "10",
      },
    };
    await put(uneven);
    const output = join(dir, "weighted.json");
    const weighted = await hostedPortfolio(manifest, "close", output, now);
    assert.deepEqual(weighted.mix.free.cost_cents, {
      compute: "4",
      storage: "1",
      transfer: "0",
      shared: "0",
      support: "50",
    });
    assert.equal(weighted.sensitivity.additional_free_at_mean_cost, "11");
    assert.equal(weighted.mix.builder.cost_cents.transfer, "2");
    assert.equal(weighted.mix.team.cost_cents.transfer, "1");
    assert.equal(weighted.cash.cloudflare_net_cents, "0");
    const snapshot = JSON.parse(await readFile(output, "utf8"));
    assert.equal(snapshot.records[2].weights.storage, String(617 * 24 * 31));
    assert.equal(snapshot.records[2].report.allocated_monthly_cost_cents, "55");
    for (const row of snapshot.records) {
      assert.equal(row.report.cash.cloudflare_net_cents, "0");
      assert.equal(row.report.billable, false);
      assert.ok(!("csv" in row));
    }
    await put({ ...uneven, accounts: [...automatic.accounts].reverse() });
    await hostedPortfolio(manifest, "verify", output, now);
    await put({ ...uneven, accounts: [c] });
    await assert.rejects(run(), /No measured basis for transfer/);
    await put({
      ...uneven,
      cloudflare: { ...uneven.cloudflare, applied_credit_cents: "0" },
    });
    const noCredit = await run();
    assert.deepEqual(noCredit.base, weighted.base);
    assert.deepEqual(noCredit.double_cost, weighted.double_cost);
    assert.equal(
      noCredit.cash.allocated_monthly_cost_after_credit_cents,
      "168",
    );
    await put({
      ...uneven,
      cost_cents: { ...uneven.cost_cents, shared: "9007199254740994" },
    });
    assert.equal(
      (await run()).allocated_monthly_cost_cents,
      "9007199254741160",
    );
    for (const [index, file] of c.usage.entries())
      await writeFile(
        join(dir, file),
        files[index].replaceAll(sample.report_id, c.report_id),
      );
    console.log(
      "Measured allocations, exact cent ties, zero basis, independent support, free costs and credit separation passed",
    );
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
