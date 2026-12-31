// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { readFile } from "node:fs/promises";

export async function checkMigrationLab(page, layout) {
  const requests = [];
  const observe = (req) => {
    if (req.method() !== "GET" || req.url().includes("local_marker"))
      requests.push(req.method());
  };
  page.on("request", observe);
  try {
    await expect(page.locator(".cm-content")).toHaveCount(2);
    const run = () =>
      page.getByRole("button", { name: "Check migration" }).click();
    const report = page.getByRole("region", { name: "Schema review" });
    const save = async (name) => {
      const result = page.waitForEvent("download");
      await page.getByRole("button", { name }).click();
      return readFile(await (await result).path());
    };
    await run();
    await expect(
      report.or(page.getByRole("alert").filter({ hasText: /./ })).first(),
    ).toBeVisible({ timeout: 35000 });
    await expect(
      report,
      page.url() + " " + (await page.getByRole("alert").allTextContents()),
    ).toContainText("paid_ticket");
    await expect(report).toContainText("Fewer rows");
    await layout();
    const json = JSON.parse((await save("Save report")).toString());
    expect(json.rowImpact.tables[0]).toMatchObject({
      before: 3,
      after: 2,
      removed: 1,
    });
    const file = await save("Save database");
    const counts = await page.evaluate(async (encoded) => {
      const worker = new Worker("/runtime/engine.js", { type: "module" });
      const send = (job) =>
        new Promise((resolve, reject) => {
          worker.onerror = () => reject(Error("worker error"));
          worker.onmessage = ({ data }) =>
            data.error ? reject(Error(data.error)) : resolve(data);
          worker.postMessage(job);
        });
      try {
        await send({
          image: Uint8Array.from(atob(encoded), (c) => c.charCodeAt(0)).buffer,
        });
        const totals = [];
        for (const branch of ["main", "migration"]) {
          const result = await send({
            branch,
            sql: "SELECT count(*) FROM tickets",
          });
          totals.push(result.results[0].rows[0][0]);
        }
        return totals;
      } finally {
        worker.terminate();
      }
    }, file.toString("base64"));
    expect(counts).toEqual(["3", "2"]);
    async function load(stage, text) {
      await page
        .getByLabel("Load " + stage + " SQL")
        .setInputFiles({
          name: "test.sql",
          mimeType: "text/plain",
          buffer: Buffer.from(text),
        });
      await expect(page.getByRole("status")).toContainText("Runs both");
    }
    await load("Migration", "ALTER TABLE local_marker ADD COLUMN test int;");
    await expect(report).toHaveCount(0);
    await run();
    await expect(
      page.getByRole("alert").filter({ hasText: "Migration ·" }),
    ).toContainText("local_marker");
    await load("Migration", "BEGIN;");
    await run();
    await expect(
      page.getByRole("alert").filter({ hasText: "Migration ·" }),
    ).toContainText("COMMIT");
    await page.getByRole("button", { name: "Clear both" }).click();
    await load("Migration", "CREATE TABLE local_marker (id int);");
    await run();
    await expect(report).toContainText("local_marker");
    await layout();
    expect(requests).toEqual([]);
    console.log(
      page.viewportSize().width,
      "Local SQL migration, JSON, exported branches, input changes, transaction and error handling passed",
    );
  } finally {
    page.off("request", observe);
  }
}
