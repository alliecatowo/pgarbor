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
  await checkComparisons(page);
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

export async function checkComparisons(page) {
  const layout = async () =>
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(page.viewportSize().width);
  for (const product of ["Supabase", "Turso", "SQLite", "Neon"]) {
    const link = page.getByRole("link", {
      name: "PGArbor vs " + product,
      exact: false,
    });
    await link.click();
    await expect(page.locator("h1")).toHaveText("PGArbor vs " + product);
    await layout();
  }
  const panel = page.getByRole("region", { name: "Branch experiment" });
  const run = async (expected) => {
    await panel.getByRole("button", { name: "Run both branches" }).click();
    await expect(panel.getByLabel("main revenue")).toHaveText("$180", {
      timeout: 35000,
    });
    await expect(panel.getByLabel("preview revenue")).toHaveText(expected);
    await layout();
  };
  await run("$240");
  await panel.getByRole("slider").press("ArrowLeft");
  await expect(panel.getByLabel("preview revenue")).toHaveText("—");
  await run("$225");
  const save = async (name) => {
    const [file] = await Promise.all([
      page.waitForEvent("download"),
      panel.getByText(name).click(),
    ]);
    return readFile(await file.path());
  };
  const baseline = (await save("Download baseline SQL")).toString();
  expect(baseline).toContain("CREATE TABLE plans");
  expect(baseline).not.toContain("UPDATE plans");
  expect((await save("Download preview SQL")).toString()).toContain(
    "monthly_usd = 15",
  );
  const file = await save("Download both branches");
  const prices = await page.evaluate(async (encoded) => {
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
      const result = [];
      for (const branch of ["main", "preview"]) {
        const report = await send({
          branch,
          sql: "SELECT monthly_usd FROM plans WHERE name = 'Team'",
        });
        result.push(report.results[0].rows[0][0]);
      }
      return result;
    } finally {
      worker.terminate();
    }
  }, file.toString("base64"));
  expect(prices).toEqual(["12", "15"]);
  console.log(
    page.viewportSize().width,
    "Comparison links, dynamic prices, SQL fixtures and re-opened branch file passed",
  );
}
