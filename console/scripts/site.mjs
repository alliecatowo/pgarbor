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
    await page.goto("/pricing");
    await expect(page.getByText(/PGArbor Cloud · Coming soon/)).toBeVisible();
    await layout();
    await page.getByRole("link", { name: "Console", exact: true }).click();
    await expect(page.locator(".cm-content")).toBeVisible();
    await layout();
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
