// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { readFileSync } from "node:fs";
const base = new URL(process.argv[2] || "http://127.0.0.1:8149");
const docs = JSON.parse(readFileSync("docs.json", "utf8"));
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
try {
  for (const width of [320, 1360]) {
    const page = await browser.newPage({
      baseURL: base.href,
      viewport: { width, height: 920 },
    });
    const errors = [];
    page.on("pageerror", (error) => errors.push(error.message));
    const layout = async () =>
      expect(
        await page.evaluate(() => document.documentElement.scrollWidth),
      ).toBe(width);
    await page.goto("/");
    await expect(page.locator("h1")).toContainText("Branch your");
    await layout();
    expect(
      await page.evaluate(() =>
        performance
          .getEntriesByType("resource")
          .some(({ name }) => name.includes(".wasm")),
      ),
    ).toBe(false);
    await page.getByRole("button", { name: "Search docs" }).click();
    await page.getByLabel("Search the guides").fill("Keycloak");
    await page.getByRole("dialog").getByRole("link").first().click();
    await expect(page.locator("article h1")).toBeVisible();
    for (const { title, path } of docs) {
      const response = await page.goto(path);
      expect(response.status(), path).toBe(200);
      await expect(page.locator("article h1")).toHaveText(title);
      await layout();
    }
    expect((await page.goto("/docs/missing-guide")).status()).toBe(404);
    await page.goto("/compatibility");
    await expect(
      page.getByRole("heading", { name: "Compatibility report" }),
    ).toBeVisible();
    await layout();
    const filters = page.getByRole("navigation", { name: "Filter cases" });
    expect(
      await filters.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await page.getByRole("link", { name: "Next →", exact: true }).click();
    await expect(page).toHaveURL(/page=2/);
    await page.getByLabel("Search cases").fill("jsonb");
    await page.getByRole("button", { name: "Search", exact: true }).click();
    await expect(page).toHaveURL(/q=jsonb/);
    await expect(page.locator("#results li").first()).toContainText(/jsonb/i);
    await page.getByLabel("Search cases").fill("no-such-case-9f9df7");
    await page.getByRole("button", { name: "Search", exact: true }).click();
    await expect(page.getByText(/No matching tests/)).toBeVisible();
    await page.getByRole("link", { name: "Clear filters" }).click();
    await expect(page.getByLabel("Search cases")).toHaveValue("");
    await expect(page.getByRole("link", { name: "Clear filters" })).toHaveCount(
      0,
    );
    await page.getByRole("link", { name: /^Open\s*\d/ }).click();
    await expect(page).toHaveURL(/mode=open/);
    await expect(page.locator("#results li").first()).toContainText("Open");
    await layout();
    await page.goto("/pricing");
    await expect(page.getByText(/PGArbor Cloud · Coming soon/)).toBeVisible();
    await layout();
    await page.getByRole("link", { name: "Console", exact: true }).click();
    await expect(page.locator(".cm-content")).toBeVisible();
    await layout();
    await expect(page.getByRole("button", { name: "Share SQL" })).toHaveCount(
      0,
    );
    await page.goto("/docs/playground");
    await page.getByRole("link", { name: "Open in playground" }).click();
    await expect(page.getByRole("dialog").locator("pre")).toContainText(
      "GROUP BY a.genre",
    );
    await page
      .getByRole("button", { name: "Load into editor" })
      .click({ timeout: 60000 });
    await page.getByRole("button", { name: "Run SQL" }).click();
    await expect(page.locator(".results th").first()).toContainText("genre");
    expect(errors).toEqual([]);
    await page.close();
    console.log(
      width,
      "home, search, all guides, 404, pricing and console passed",
    );
  }
} finally {
  await browser.close();
}
