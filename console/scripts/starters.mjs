// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { readFile } from "node:fs/promises";

export async function checkStarters(page) {
  await page.goto("/compare/");
  await expect(page.getByText("Try the price change")).toHaveAttribute(
    "href",
    "/demo?template=subscriptions",
  );
  const [example] = await Promise.all([
    page.waitForEvent("download"),
    page.getByText("Download SQL").click(),
  ]);
  expect(example.suggestedFilename()).toBe("compare-seats.sql");
  const script = await readFile(await example.path(), "utf8");
  expect(script.match(/SELECT p.name/g)).toHaveLength(2);
  expect(script).toContain("UPDATE plans SET monthly_usd = 16");
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    page.viewportSize().width,
  );
  await page.goto("/templates");
  for (const [name, action, initial, changed] of [
    [
      "Subscriptions",
      "Raise Team to $16",
      ["Team", "15", "180"],
      ["Team", "15", "240"],
    ],
    [
      "Deployments",
      "Retry the API build",
      ["api", "failed"],
      ["api", "passed"],
    ],
    ["Fulfillment", "Receive 10 lights", ["light", "-4"], ["light", "6"]],
  ]) {
    await page.getByRole("tab", { name }).click();
    const panel = page.getByRole("tabpanel", { name });
    await expect(panel.locator(".hljs-keyword").first()).toBeVisible();
    const [download] = await Promise.all([
      page.waitForEvent("download", { timeout: 10000 }),
      panel.getByText("Download SQL").click(),
    ]);
    const sql = await readFile(await download.path(), "utf8");
    expect(sql).toContain("CREATE TABLE");
    expect(sql).toContain(
      await panel
        .locator("code")
        .filter({ hasText: "SELECT" })
        .first()
        .textContent(),
    );
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(page.viewportSize().width);
    const [lab] = await Promise.all([
      page.waitForEvent("popup", { timeout: 10000 }),
      panel.getByText("Open playground").click(),
    ]);
    const button = (name) => lab.getByRole("button", { name });
    const row = lab
      .locator(".results tbody tr")
      .filter({ hasText: initial[0] })
      .locator("td");
    const run = async (name) => {
      await button("Examples").click();
      await lab.getByRole("menuitem", { name, exact: true }).click();
      await button("Run SQL").click();
    };
    await expect(row).toHaveText(initial, { timeout: 45000 });
    await run(action);
    await expect(row).toHaveText(changed);
    await button("Share SQL").click();
    const link = await lab.getByLabel("SQL link").inputValue();
    expect(link).toContain("?template=" + name.toLowerCase() + "#sql=");
    await lab.keyboard.press("Escape");
    await button("Switch branch, current branch preview").click();
    await lab.getByRole("menuitem", { name: /^main/ }).click();
    await expect(button("Switch branch, current branch main")).toBeVisible();
    await run("Baseline query");
    await expect(row).toHaveText(initial);
    await lab.goto("about:blank");
    await lab.goto(link);
    await expect(lab.getByRole("dialog")).toContainText("Review shared SQL");
    await button("Load into editor").click({ timeout: 45000 });
    await expect(row).toHaveCount(0);
    await button("Run SQL").click();
    await expect(row).toHaveText(changed);
    await lab.close();
    console.log(
      page.viewportSize().width,
      name,
      "download, preview change, SQL link and main isolation passed",
    );
  }
}
