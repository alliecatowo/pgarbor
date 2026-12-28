// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { mkdtemp, readFile, readdir, stat, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { usageCsv } from "../lib/usage-csv.ts";
import { collectUsage } from "./hosted-usage.mjs";
export async function checkCollection(db, initial, other) {
  const root = await mkdtemp(join(tmpdir(), "pgarbor-usage-"));
  try {
    const a = { alias: "first", report_id: initial.report_id };
    const b = { alias: "second", report_id: other.report_id };
    let reads = 0;
    const run = (
      list,
      execute = (sql, mode) => {
        reads++;
        assert.equal(mode, "--local");
        const rows = db.prepare(sql).all();
        assert.doesNotMatch(
          JSON.stringify(rows),
          /alice|bob|Confidential|hidden|trace/,
        );
        return rows;
      },
    ) => collectUsage(list, root, "--local", execute);
    await assert.rejects(run([a, a]), /duplicate/);
    await assert.rejects(run([a, { ...b, alias: a.alias }]), /duplicate/);
    await assert.rejects(run([{ ...a, alias: "../bad" }]), /alias/);
    await assert.rejects(
      run([{ ...a, report_id: a.report_id + "'" }]),
      /reporting ID/,
    );
    await assert.rejects(collectUsage([a], root, "--other"), /Usage/);
    assert.equal(reads, 0);
    await assert.rejects(
      run([a, { ...b, report_id: "meter_" + "f".repeat(32) }]),
      /Missing account/,
    );
    await assert.rejects(
      run([a], (sql) =>
        db
          .prepare(sql)
          .all()
          .map((row) => ({
            ...row,
            transfers: '[{"scope":"other","bytes":15}]',
          })),
      ),
      /Unexpected/,
    );
    await assert.rejects(
      run([a, b], (sql) =>
        db
          .prepare(sql)
          .all()
          .map((row, i) => (i ? { ...row, today: "2000-01-01" } : row)),
      ),
      /day changed/,
    );
    assert.deepEqual(await readdir(root), []);
    const summary = await run([b, a]);
    assert.deepEqual(summary, {
      day: initial.today,
      accounts: 2,
      source: "local",
    });
    const path = join(root, initial.today);
    assert.equal((await stat(path)).mode & 0o777, 0o700);
    for (const [name, report] of [
      ["first", initial],
      ["second", other],
    ]) {
      const file = join(path, name + ".csv");
      assert.equal((await stat(file)).mode & 0o777, 0o600);
      assert.equal(await readFile(file, "utf8"), usageCsv(report));
    }
    await assert.rejects(run([a]), { code: "EEXIST" });
    assert.deepEqual(
      JSON.parse(await readFile(join(path, "complete.json"), "utf8")),
      summary,
    );
    console.log(
      "Scoped operator usage, console CSV equality, file permissions, missing accounts, rollover and repeat protection passed",
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}
