// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import "./capacity-check.mjs";
import { checkArchive } from "./query-archive-check.mjs";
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
  await page
    .getByRole("textbox", { name: "SQL query", exact: true })
    .fill("SELECT sum(tickets) FROM sales;");
  await click("Run");
  await expect(page.locator("td").first()).toHaveText("3515");
  await click("Export rows");
  const [exportedResult] = await Promise.all([
    page.waitForEvent("download"),
    click("Download JSON"),
  ]);
  const payload = JSON.parse(
    await readFile(await exportedResult.path(), "utf8"),
  );
  await exportedResult.delete();
  expect(payload.rows).toEqual([["3515"]]);
  expect(payload.exported).toBe(1);
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).toBeHidden();
  console.log("Cloud SQL result download passed");
  const editor = page.getByRole("textbox", { name: "SQL query", exact: true });
  const library = page.getByRole("dialog");
  const draft = "UPDATE sales SET tickets = 0;";
  await editor.fill(draft);
  await click("Saved queries");
  await library.getByLabel("Query title").fill("Ticket changes");
  await click("Save query");
  await expect(library.getByText("1 of 20")).toBeVisible();
  await page.keyboard.press("Escape");
  await editor.fill("SELECT 2");
  await click("Saved queries");
  await library.getByLabel("Search saved queries").fill("ticket");
  await click("Ticket changes");
  expect(
    await library.evaluate((d) => d.scrollWidth <= d.clientWidth + 1),
  ).toBe(true);
  page.once("dialog", (d) => d.dismiss());
  await click("Load query");
  await expect(library).toBeVisible();
  page.once("dialog", (d) => d.accept());
  await click("Load query");
  await expect(library).toBeHidden();
  await expect(editor).toHaveText(draft);
  await expect(page.locator("td")).toHaveCount(0);
  await expect(page.getByLabel("Cloud branch")).toHaveValue("main");
  const [file] = await Promise.all([
    page.waitForEvent("download"),
    click("Download SQL"),
  ]);
  expect(await readFile(await file.path(), "utf8")).toBe(draft);
  await file.delete();
  await editor.fill("SELECT 42");
  await click("Saved queries");
  await click("Ticket changes");
  page.once("dialog", (d) => d.accept());
  await click("Replace saved query");
  await expect(library.getByText(/Query saved/)).toBeVisible();
  await expect(
    library.getByRole("button", { name: "Refresh list" }),
  ).toBeEnabled();
  await page.keyboard.press("Escape");
  await expect(library).toBeHidden();
  await checkArchive(page, click, editor);
  await click("Ticket changes");
  await expect(library.locator("pre").first()).toHaveText("SELECT 42");
  page.once("dialog", (d) => d.accept());
  await click("Delete query");
  await expect(library.getByText("0 of 20")).toBeVisible();
  await page.keyboard.press("Escape");
  console.log(
    "Private saved SQL, mobile search, declined replacement, download, edit and deletion passed",
  );
  await click("New tab");
  await expect(editor).toHaveText("");
  await editor.fill(draft);
  await page.getByText("Tab files", { exact: true }).click();
  const [tabs] = await Promise.all([
    page.waitForEvent("download"),
    click("Download tabs"),
  ]);
  const savedTabs = JSON.parse(await readFile(await tabs.path(), "utf8"));
  await tabs.delete();
  expect(savedTabs).toEqual({
    format: "pgarbor-query-tabs-v1",
    active: 1,
    tabs: [
      { branch: "main", text: "SELECT 42" },
      { branch: "main", text: draft },
    ],
  });
  page.once("dialog", (d) => d.dismiss());
  await click("Close tab");
  await expect(editor).toHaveText(draft);
  page.once("dialog", (d) => d.accept());
  await click("Close tab");
  await expect(editor).toHaveText("SELECT 42");
  const upload = (value) =>
    page.getByLabel("Open tab file").setInputFiles({
      name: "queries.json",
      mimeType: "application/json",
      buffer: Buffer.from(JSON.stringify(value)),
    });
  await upload({
    ...savedTabs,
    active: 0,
    tabs: [{ branch: "does-not-exist", text: draft }],
  });
  await expect(page.getByText(/branch in this file is missing/)).toBeVisible();
  await upload({ ...savedTabs, active: 9 });
  await expect(page.getByText(/Choose a valid PGArbor tab file/)).toBeVisible();
  await upload(savedTabs);
  await click("Cancel import");
  await expect(editor).toHaveText("SELECT 42");
  await upload(savedTabs);
  await click("Replace tabs");
  await expect(editor).toHaveText(draft);
  await expect(page.locator("td")).toHaveCount(0);
  for (let i = 2; i < 8; i++) await click("New tab");
  await expect(
    page.getByRole("button", { name: "New tab", exact: true }),
  ).toBeDisabled();
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= innerWidth,
    ),
  ).toBe(true);
  console.log(
    "Mobile tab file, declined close, invalid branch, cancel, restore without execution and tab limit passed",
  );
  page.once("dialog", (d) => d.accept());
  await click("Projects");
  const summary = page.getByLabel("Account overview", { exact: true });
  await expect(summary).toContainText("118 of 120 left");
  await click("Refresh account overview");
  await expect(summary).toContainText("118 of 120 left");
  await page.getByRole("link", { name: "Workspace", exact: true }).click();
  await click("Usage");
  await expect(page.getByRole("dialog")).toContainText("118 of 120");
  await click("Plan capacity");
  const planner = page.getByRole("region", { name: "Capacity planner" });
  await expect(planner).toContainText("No full UTC days yet");
  await expect(planner).toContainText("Fill in missing estimates");
  await expect(planner.getByLabel("Compute hours")).toHaveValue("");
  await planner.getByLabel("Compute hours").fill("2");
  await planner.getByLabel("Outbound (GB)").fill("0.5");
  await expect(planner).toContainText("Builder fits this scenario");
  await planner.getByLabel("Backup days required").fill("7");
  await expect(planner).toContainText("Above Builder limits · Backup days");
  await planner.getByLabel("Add a PR preview workload").check();
  await expect(planner).toContainText("+180");
  await planner.getByLabel("Organization members").fill("3");
  await click("Yearly");
  await expect(planner).toContainText("Team fits this scenario");
  await expect(planner).toContainText("$290");
  await expect(planner).toContainText("Checkout is disabled");
  expect(
    await page
      .getByRole("dialog")
      .evaluate((d) => d.scrollWidth <= d.clientWidth + 1),
  ).toBe(true);
  await click("Reset estimates");
  await expect(planner.getByLabel("Backup days required")).toHaveValue("1");
  await expect(
    planner.getByLabel("Add a PR preview workload"),
  ).not.toBeChecked();
  await expect(planner.getByLabel("Compute hours")).toHaveValue("");
  await click("History");
  await expect(planner).toBeHidden();
  console.log(
    "Mobile capacity estimates, plan fit, annual prices and reset passed",
  );
  const [report] = await Promise.all([
    page.waitForEvent("download"),
    click("Export 31 days"),
  ]);
  const csv = await readFile(await report.path(), "utf8");
  await report.delete();
  const reportingId = csv.split("\n")[1].split(",")[15];
  expect(reportingId).toMatch(/^meter_[a-f0-9]{32}$/);
  const code = page.getByText(reportingId, { exact: true });
  await expect(code).toBeHidden();
  await page.getByText("Usage reporting ID", { exact: true }).click();
  await expect(code).toBeVisible();
  await page.evaluate(() => {
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: async (value) => {
          window.copiedReport = value;
        },
      },
    });
  });
  await click("Copy reporting ID");
  await expect(page.getByText("Reporting ID copied.")).toBeVisible();
  expect(await page.evaluate(() => window.copiedReport)).toBe(reportingId);
  await page.evaluate(() => {
    delete navigator.clipboard;
    delete window.copiedReport;
  });
  await expect(page.getByRole("dialog")).toBeVisible();
  expect(
    await page
      .getByRole("dialog")
      .evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
  ).toBe(true);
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
  if (baseURL === "http://localhost:8149") {
    // Replay a prior month locally without changing the disposable user's ledger.
    await page.route("**/api/free/usage", async (route) => {
      const original = await route.fetch();
      const json = await original.json();
      await route.fulfill({
        response: original,
        json: {
          ...json,
          today: "2028-03-03",
          since: "2028-02-01",
          transfer_start: "2028-02-01",
          used: 0,
          recorded_today: 0,
          requests: [
            {
              day: "2028-02-29",
              scope: "project",
              requests: 75,
              timed: 75,
              wall_ms: 36000,
              cpu_ms: 1200,
            },
          ],
          transfers: [{ day: "2028-02-29", scope: "file", bytes: 500000000 }],
          samples: [],
        },
      });
    });
    await click("Refresh usage");
    await click("Plan capacity");
    await expect(planner).toContainText("No sampled day exceeds");
    await expect(planner.getByLabel("Compute hours")).toHaveValue("0.01");
    await click("2×");
    await expect(planner).toContainText("1 of 30 days would exceed");
    await expect(planner.getByLabel("Compute hours")).toHaveValue("0.02");
    await expect(planner.getByLabel("Outbound (GB)")).toHaveValue("1");
    await click("10×");
    await expect(planner).toContainText("Team fits this scenario");
    await expect(planner.getByLabel("Outbound (GB)")).toHaveValue("5");
    console.log(
      "Mobile historical usage replay, free cap pressure and projected plan change passed",
    );
  }
  await page.keyboard.press("Escape");
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    320,
  );
  if (baseURL === "http://localhost:8149") {
    const { owner, project } = await (
      await ctx.request.get("/api/free/me")
    ).json();
    const headers = {
      origin: baseURL,
      "x-workspace-owner": owner,
      "x-revision": String(project.revision),
    };
    const path = "/api/free/saved-queries";
    // JSON escapes each control character to six bytes, just under 1 MiB total.
    const queries = Array.from({ length: 20 }, (_, i) => ({
      title: "bulk " + i,
      statement: "\u0001".repeat(8192),
    }));
    const data = { action: "restore", queries };
    expect(Buffer.byteLength(JSON.stringify(data))).toBeGreaterThan(980000);
    expect((await ctx.request.post(path, { headers, data })).status()).toBe(
      204,
    );
    const loaded = await (await ctx.request.get(path, { headers })).json();
    expect(loaded.queries).toHaveLength(20);
    expect(
      loaded.queries.every((q) => q.statement === queries[0].statement),
    ).toBe(true);
    console.log("Full library round trip through the Next gateway passed");
  }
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
