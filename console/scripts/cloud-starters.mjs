// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0

import { chromium, expect } from "@playwright/test";
import { randomBytes } from "node:crypto";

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
  for (const hosted of [true, false]) {
    const ctx = await browser.newContext({
      baseURL,
      viewport: { width: hosted ? 320 : 1360, height: 844 },
    });
    const page = await ctx.newPage();
    page.setDefaultTimeout(20000);
    const click = (name) =>
      page.getByRole("button", { name, exact: true }).click();
    await page.goto("/templates");
    await page.getByRole("link", { name: "Create free cloud project" }).click();
    await expect(page.getByText(/Selected starter/)).toBeVisible();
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
    await expect(page.getByLabel("Project name")).toHaveValue("Subscriptions");
    await expect(page.getByLabel("Start with")).toHaveValue("subscriptions");
    await expect(page.getByLabel("Open in")).toHaveValue("hosted");
    if (!hosted) await page.getByLabel("Open in").selectOption("browser");
    await click("Create project");
    if (hosted) {
      await expect(page.getByLabel("Cloud branch")).toHaveValue("preview", {
        timeout: 45000,
      });
      await click("Run");
      await expect(
        page.locator("td").filter({ hasText: /^180$/ }),
      ).toBeVisible();
      await click("Query 2 · preview");
      page.once("dialog", (d) => d.accept());
      await click("Run & save");
      await expect(
        page.locator("td").filter({ hasText: /^240$/ }),
      ).toBeVisible();
      await click("Query 3 · main");
      await click("Run");
      await expect(
        page.locator("td").filter({ hasText: /^180$/ }),
      ).toBeVisible();
    } else {
      await expect(
        page.getByLabel("Switch branch, current branch preview"),
      ).toBeVisible({ timeout: 45000 });
      await page.getByRole("button", { name: /^Run SQL/ }).click();
      await expect(page.locator(".results")).toContainText("180");
    }
    await page.close();
    const back = await ctx.newPage();
    await back.goto("/console?template=deployments");
    await expect(
      back.getByText(/free project is already in use/),
    ).toBeVisible();
    await expect(back.getByLabel("Project name", { exact: true })).toHaveCount(
      0,
    );
    const { owner, project } = await (
      await ctx.request.get("/api/free/me")
    ).json();
    expect(project.name).toBe("Subscriptions");
    for (const branch of ["main", "preview"]) {
      const res = await ctx.request.post("/api/free/workspace/query", {
        headers: {
          origin: baseURL,
          "x-workspace-owner": owner,
          "x-revision": String(project.revision),
        },
        data: {
          branch,
          sql: "SELECT monthly_usd FROM plans WHERE id=2",
          save: false,
        },
      });
      expect((await res.json()).results[0].rows).toEqual([
        [hosted && branch === "preview" ? "16" : "12"],
      ]);
    }
    console.log(
      hosted ? "Hosted" : "Browser",
      "starter signup, branch isolation, reopen and existing project protection passed",
    );
  }
} finally {
  try {
    await cleanup(clients, { origin: baseURL }, password);
  } finally {
    await browser.close();
  }
}
