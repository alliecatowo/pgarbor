// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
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
    const migration =
      "CREATE TABLE schedule (day int); INSERT INTO schedule VALUES (12); SELECT price FROM shows WHERE id=1;";
    await page.locator("#migration-file").setInputFiles({
      name: "example.sql",
      mimeType: "text/plain",
      buffer: Buffer.from(migration),
    });
    await expect(sql).toHaveValue(migration);
    const download = page.waitForEvent("download");
    await click("Save SQL file");
    expect(await readFile(await (await download).path(), "utf8")).toBe(
      migration,
    );
    await click("Test on copy");
    await expect(dialog.getByText("schedule.day")).toBeVisible();
    await expect(dialog.locator("td").last()).toHaveText("25");
    expect(
      await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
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
