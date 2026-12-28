// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
try {
  for (const width of [1370, 320]) {
    const page = await browser.newPage({ viewport: { width, height: 820 } });
    page.setDefaultTimeout(9000);
    const click = (name) => page.getByRole("button", { name }).click();
    const errors = [];
    let downloads = 0;
    page.context().on("request", (req) => {
      if (new URL(req.url()).pathname.endsWith(".wasm")) downloads++;
    });
    page.on("pageerror", (e) => errors.push(e.message));
    await page.goto(process.argv[2] || "http://127.0.0.1:3000");
    await expect(page.getByText("Velvet Circuit").first()).toBeVisible({
      timeout: 30000,
    });
    await click("New branch");
    await page.getByLabel("Branch name").fill("feature");
    await click("Create branch");
    await click("Examples");
    await page.getByText("Raise one ticket price").click();
    await click("Run SQL");
    await expect(page.locator("td").last()).toHaveText("25");
    await click("Preview SQL");
    const dialog = page.getByRole("dialog");
    const sql = page.getByLabel("Migration SQL");
    async function testCopy({ shortcut = false } = {}) {
      if (shortcut) await sql.press("Control+Enter");
      else await click("Test on copy");
      // Allow the worker's 30s deadline plus rendering time. A rejected
      // migration must still satisfy the specific error assertions below.
      const ready = dialog.getByRole("button", { name: "Keep branch" });
      await expect(ready.or(dialog.getByRole("alert"))).toBeVisible({
        timeout: 32000,
      });
    }
    await sql.fill("BEGIN;");
    await testCopy();
    await expect(dialog.getByRole("alert")).toContainText(
      "End the transaction",
    );
    await sql.fill(
      "CREATE TABLE schedule (day int); SELECT * FROM missing_table;",
    );
    await testCopy();
    await expect(dialog.getByRole("alert")).toContainText("unchanged");
    const migration = `ALTER TABLE shows ALTER COLUMN price SET DEFAULT 17;
ALTER TABLE shows ALTER COLUMN price SET NOT NULL;
ALTER TABLE shows ADD CONSTRAINT positive_price CHECK (price > 0);
CREATE INDEX shows_price ON shows(price);
CREATE TABLE schedule(day int);
INSERT INTO schedule VALUES (12);
SELECT price FROM shows WHERE id=1;`;
    await page.locator("#migration-file").setInputFiles({
      name: "example.sql",
      mimeType: "text/plain",
      buffer: Buffer.from(migration),
    });
    await expect(sql.locator(".cm-line")).toHaveText(migration.split("\n"));
    const download = page.waitForEvent("download");
    await click("Save SQL file");
    expect(await readFile(await (await download).path(), "utf8")).toBe(
      migration,
    );
    await sql.press("Control+Home");
    await sql.press("Shift+End");
    await testCopy({ shortcut: true });
    await expect(dialog.getByText("schedule.day")).toBeVisible();
    await expect(dialog.locator("td").last()).toHaveText("25");
    expect(
      await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    const review = dialog.getByRole("region", { name: "Schema review" });
    await expect(
      review.getByText("shows.price", { exact: true }),
    ).toBeVisible();
    await expect(
      review.getByText("shows.shows_price", { exact: true }),
    ).toBeVisible();
    await expect(
      review.getByText("shows.positive_price", { exact: true }),
    ).toBeVisible();
    await review.getByLabel("Schema object type").selectOption("Index");
    await expect(review.getByText("Showing 1 of 4")).toBeVisible();
    await expect(review.getByText("schedule.day")).toHaveCount(0);
    await review.getByLabel("Filter schema changes").fill("schedule");
    await expect(review.getByText("Showing 0 of 4")).toBeVisible();
    const saving = page.waitForEvent("download");
    await click("Save report");
    const report = JSON.parse(
      await readFile(await (await saving).path(), "utf8"),
    );
    expect(report.sqlSha256).toBe(
      createHash("sha256").update(migration).digest("hex"),
    );
    expect(report.sourceImageSha256).toMatch(/^[0-9a-f]{64}$/);
    expect(report.base).toBe("feature");
    expect(report.rowImpact.state).toBe("compared");
    expect(report.rowImpact.tables).toContainEqual({
      table: "schedule",
      before: null,
      after: 1,
      added: 1,
      removed: 0,
    });
    expect(JSON.stringify(report)).not.toContain("Velvet Circuit");
    expect(report.changes).toHaveLength(4);
    expect(report.changes).toContainEqual({
      kind: "Column",
      table: "shows",
      name: "price",
      before: "integer NULL",
      after: "integer DEFAULT 17 NOT NULL",
    });
    expect(JSON.stringify(report)).not.toContain("SELECT price");
    expect(report).not.toHaveProperty("results");
    await review.getByRole("button", { name: "Clear filters" }).click();
    await expect(review.getByRole("listitem")).toHaveCount(4);
    await click("Edit SQL");
    const impact = dialog.getByRole("region", { name: "Row comparison" });
    await sql.fill(`DELETE FROM sales WHERE id = 1;
UPDATE shows SET price = 55 WHERE id = 1;
ALTER TABLE stages ADD COLUMN roof int;
CREATE TABLE "quoted""table" (id int);
INSERT INTO "quoted""table" VALUES (1),(1),(NULL);`);
    await testCopy();
    await expect(impact.getByText("Fewer rows or dropped table")).toBeVisible();
    await expect(impact.getByText("10 → 9")).toBeVisible();
    await expect(
      impact.getByText("Counts only", { exact: true }),
    ).toBeVisible();
    await expect(impact.getByText("6 → 6")).toBeVisible();
    await expect(impact.getByText("New → 3")).toBeVisible();
    const rowSave = page.waitForEvent("download");
    await click("Save report");
    const rowReport = JSON.parse(
      await readFile(await (await rowSave).path(), "utf8"),
    );
    expect(rowReport.rowImpact.tables).toContainEqual({
      table: "shows",
      before: 6,
      after: 6,
      removed: 1,
      added: 1,
    });
    expect(rowReport.rowImpact.tables).toContainEqual({
      table: "sales",
      before: 10,
      after: 9,
      removed: 1,
      added: 0,
    });
    expect(rowReport.rowImpact.tables).toContainEqual({
      table: "stages",
      before: 3,
      after: 3,
    });
    expect(
      await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await click("Edit SQL");
    await sql.fill(
      Array.from(
        { length: 29 },
        (_, i) => "CREATE TABLE extra_" + i + "(id int);",
      ).join("\n"),
    );
    await testCopy();
    await expect(dialog.getByText(/more than 32 public tables/)).toBeVisible();
    await click("Edit SQL");
    await page.getByLabel("Compare rows in public tables").uncheck();
    await sql.fill("SELECT 1");
    await testCopy();
    await expect(review.getByText("Row comparison off.")).toBeVisible();
    await expect(review.getByText(/No column/)).toBeVisible();
    await click("Discard preview");
    await expect(page.locator("td").last()).toHaveText("25");
    await click("Preview SQL");
    await sql.fill(`${migration}
CREATE TABLE copies (value int);
INSERT INTO copies VALUES (NULL),(7),(7);
CREATE TABLE bulk (id int);
INSERT INTO bulk SELECT generate_series(1,501); SELECT price FROM shows WHERE id=1;`);
    await testCopy();
    await click("Keep branch");
    await expect(
      page.getByText("migration-1", { exact: true }).first(),
    ).toBeVisible();
    await expect(page.locator("td").last()).toHaveText("25");
    await click("Examples");
    await page.getByText("Browse schedule").click();
    await click("Run SQL");
    await expect(page.locator("td").last()).toHaveText("12");
    await click("Preview SQL");
    await sql.fill(
      "DELETE FROM copies; INSERT INTO copies VALUES (7),(NULL); UPDATE bulk SET id=0 WHERE id=1;",
    );
    await testCopy();
    await expect(impact.getByText("501 → 501")).toBeVisible();
    await expect(
      impact.getByText("Counts only", { exact: true }),
    ).toBeVisible();
    await expect(impact.getByText("−1 removed")).toBeVisible();
    await expect(impact.getByText(/added/i)).toHaveCount(0);
    await click("Edit SQL");
    await sql.fill(
      "DROP INDEX shows_price; ALTER TABLE shows DROP CONSTRAINT positive_price; DROP TABLE schedule;",
    );
    await testCopy();
    await expect(impact.getByText("1 → Dropped")).toBeVisible();
    await expect(review.getByText("Removed", { exact: true })).toHaveCount(3);
    await click("Discard preview");
    await click("Branches");
    await page
      .locator(".record")
      .filter({ hasText: "feature" })
      .getByRole("button", { name: "Switch" })
      .click();
    await click("Examples");
    await expect(page.getByText("Browse schedule")).toHaveCount(0);
    await page.keyboard.press("Escape");
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    expect(errors).toEqual([]);
    console.log(
      width,
      "SQL migration, row impact, report, discard, keep and source branch passed",
    );
    expect(downloads, "one engine load across migration workers").toBe(1);
    await page.close();
  }
} finally {
  await browser.close();
}
