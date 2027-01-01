// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { readFile } from "node:fs/promises";

export async function checkHub(page, layout) {
  const navigation = page.getByRole("navigation", { name: "SDK language" });
  for (const [label, file, install] of [
    ["Python", "query.py", "pip install"],
    ["Go", "main.go", "go get"],
    ["Rust", "main.rs", "cargo add"],
    ["Node.js", "query.mjs", "npm install"],
  ]) {
    const link = navigation.getByRole("link", { name: label });
    await link.click();
    await expect(link).toHaveAttribute("aria-current", "page");
    await layout();
    await expect(page.locator("main")).toContainText(install);
    const code = page
      .locator(".snippet code")
      .filter({ hasText: "SELECT $1::int + 1 AS answer" });
    await expect(code.locator(".hljs-string").first()).toBeVisible();
    const pending = page.waitForEvent("download", { timeout: 10000 });
    await page.getByRole("link", { name: "Download " + file }).click();
    const download = await pending;
    expect(download.suggestedFilename()).toBe(file);
    expect(await readFile(await download.path(), "utf8")).toBe(
      (await code.textContent()).trimEnd() + "\n",
    );
    await download.delete();
  }
  await page.getByRole("button", { name: "Agents", exact: true }).click();
  await expect(page.locator(".directory a")).toHaveCount(2);
  await layout();
}
