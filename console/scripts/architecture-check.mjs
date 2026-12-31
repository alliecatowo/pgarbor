// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { readFile } from "node:fs/promises";

export async function checkArchitecture(page) {
  await page.goto("/architecture/");
  const commands = page.locator(".snippet pre code");
  await expect(commands).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
  await expect(commands.locator(".hljs-string")).toHaveCount(2);
  const lab = page.getByRole("region", { name: "Branch experiment" });
  const slider = lab.getByRole("slider");
  const download = lab.getByRole("button", { name: "Download restock.pga" });
  const requests = [];
  const observe = (req) => {
    if (req.method() !== "GET" || req.url().includes("/api/"))
      requests.push(req.method());
  };
  page.on("request", observe);
  try {
    for (const [key, total] of [
      ["Home", 1001],
      ["End", 1100],
    ]) {
      await slider.press(key);
      await expect(download).toHaveCount(0);
      await lab.getByRole("button", { name: "Run experiment" }).click();
      await expect(download).toBeVisible({ timeout: 60000 });
      await expect(lab.locator(".model-row strong")).toHaveText([
        "1000 units",
        total + " units",
      ]);
      const sizes = (
        await lab.getByText(/^[0-9,]+ bytes$/).allTextContents()
      ).map((s) => parseInt(s.replaceAll(",", ""), 10));
      expect(sizes).toHaveLength(3);
      expect(sizes[0]).toBeGreaterThan(0);
      const [file] = await Promise.all([
        page.waitForEvent("download"),
        download.click(),
      ]);
      expect(file.suggestedFilename()).toBe("restock.pga");
      const bytes = await readFile(await file.path());
      expect(bytes.length).toBe(sizes[2]);
      expect(bytes.subarray(0, 7).toString()).toBe("PGARBOR");
      expect(
        await page.evaluate(() => document.documentElement.scrollWidth),
      ).toBe(page.viewportSize().width);
      console.log(
        page.viewportSize().width,
        total,
        "units, exported bytes",
        sizes.join(" / "),
      );
    }
    expect(requests).toEqual([]);
  } finally {
    page.off("request", observe);
  }
}
