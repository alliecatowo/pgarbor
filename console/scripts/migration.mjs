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
    await sql.fill("BEGIN;");
    await click("Test on copy");
    await expect(dialog.getByRole("alert")).toContainText(
      "End the transaction",
    );
    await sql.fill(
      "CREATE TABLE schedule (day int); SELECT * FROM missing_table;",
    );
    await click("Test on copy");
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
    await sql.press("Control+Enter");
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
    await sql.fill("SELECT 1");
    await click("Test on copy");
    await expect(review.getByText(/No column/)).toBeVisible();
    await click("Discard preview");
    await expect(page.locator("td").last()).toHaveText("25");
    await click("Preview SQL");
    await sql.fill(migration);
    await click("Test on copy");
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
      "DROP INDEX shows_price; ALTER TABLE shows DROP CONSTRAINT positive_price; DROP TABLE schedule;",
    );
    await click("Test on copy");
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
      "SQL file exchange, error isolation, preview, discard, keep and source branch passed",
    );
    await page.close();
  }
} finally {
  await browser.close();
}
