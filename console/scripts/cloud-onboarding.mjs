// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { randomBytes } from "node:crypto";
import { readFile } from "node:fs/promises";
import { batch } from "./databricks-usage.mjs";
import { cleanup } from "./cloud-test-cleanup.mjs";

const baseURL = process.argv[2] || "http://localhost:8149";
if (!["http://localhost:8149", "https://pgarbor.vercel.app"].includes(baseURL))
  throw Error("Unexpected host");
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
const password = randomBytes(18).toString("hex");
const clients = [];
try {
  const ctx = await browser.newContext({
    baseURL,
    viewport: { width: 320, height: 844 },
  });
  const page = await ctx.newPage();
  page.setDefaultTimeout(20000);
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  await page.goto("/console");
  await page
    .getByLabel("Username")
    .fill("sql" + randomBytes(7).toString("hex"));
  await page.getByLabel("Password", { exact: true }).fill(password);
  const registered = page.waitForResponse((r) =>
    r.url().endsWith("/api/free/sign-up/email"),
  );
  await click("Create free account");
  const res = await registered;
  expect(res.ok(), "signup HTTP " + res.status()).toBe(true);
  clients.push(ctx);
  await page.getByLabel("Project name").fill("Summer shows");
  await page.getByLabel("Start with").selectOption("festival");
  await page.getByLabel("Open in", { exact: false }).selectOption("hosted");
  await click("Create project");
  await expect(page.getByLabel("Cloud branch")).toHaveValue("main", {
    timeout: 30000,
  });
  await page.getByLabel("SQL query").fill("SELECT sum(tickets) FROM sales;");
  await click("Run");
  await expect(page.locator("td").first()).toHaveText("3515");
  await click("Projects");
  const summary = page.getByLabel("Account overview", { exact: true });
  await expect(summary).toContainText("118 of 120 left");
  await click("Refresh account overview");
  await expect(summary).toContainText("118 of 120 left");
  await page.getByRole("link", { name: "Workspace", exact: true }).click();
  await click("Usage");
  await expect(page.getByRole("dialog")).toContainText("118 of 120");
  const [report] = await Promise.all([
    page.waitForEvent("download"),
    click("Export 31 days"),
  ]);
  const csv = await readFile(await report.path(), "utf8");
  await report.delete();
  // A brand-new account has only today's two requests. Its export must
  // pass schema validation without publishing an open day.
  expect(csv.trimEnd().split("\n").at(-1).split(",")[1]).toBe("2");
  expect(() => batch([csv])).toThrow(/No closed usage days/);
  const [guide] = await Promise.all([
    page.waitForEvent("popup"),
    page.getByRole("link", { name: /Export to Databricks/ }).click(),
  ]);
  await expect(guide.locator("#export-usage-to-databricks")).toHaveText(
    "Export usage to Databricks",
  );
  await guide.close();
  await page.keyboard.press("Escape");
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    320,
  );
  console.log(
    "Mobile signup, project creation, hosted starter data, usage overview and report passed",
  );
} finally {
  try {
    await cleanup(clients, { origin: baseURL }, password);
  } finally {
    await browser.close();
  }
}
