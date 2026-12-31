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
const ctx = await browser.newContext({
  baseURL,
  viewport: { width: 320, height: 844 },
});
const password = randomBytes(18).toString("hex");
const username = "lab" + randomBytes(7).toString("hex");
let created = false;
try {
  const page = await ctx.newPage();
  page.setDefaultTimeout(20000);
  const api = [];
  page.on("request", (r) => {
    if (new URL(r.url()).pathname.startsWith("/api/free/"))
      api.push(r.method() + " " + new URL(r.url()).pathname);
  });
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  const dialog = page.getByRole("dialog");
  const writes = () => api.filter((call) => call.startsWith("PUT "));
  await page.goto("/demo?template=subscriptions");
  const row = page
    .locator(".results tbody tr")
    .filter({ hasText: "Team" })
    .locator("td");
  await expect(row).toHaveText(["Team", "15", "180"], { timeout: 45000 });
  await click("Examples");
  await page.getByRole("menuitem", { name: "Raise Team to $16" }).click();
  await page.getByRole("button", { name: /^Run SQL/ }).click();
  await expect(row).toHaveText(["Team", "15", "240"]);
  expect(api).toEqual([]);
  await click("Save a cloud copy");
  await expect(dialog).toContainText("2 branches");
  const popup = page.waitForEvent("popup");
  await dialog.getByRole("link", { name: /Sign in or create/ }).click();
  const auth = await popup;
  await auth.getByLabel("Username").fill(username);
  await auth.getByLabel("Password", { exact: true }).fill(password);
  const signup = auth.waitForResponse((r) =>
    r.url().endsWith("/sign-up/email"),
  );
  await auth.getByRole("button", { name: "Create free account" }).click();
  const response = await signup;
  created = response.ok();
  expect(created, "Signup HTTP " + response.status()).toBe(true);
  await expect(auth.getByLabel("Project name")).toBeVisible();
  await auth.close();
  await click("Check account again");
  await expect(dialog).toContainText(username);
  await expect(dialog.getByLabel("Project name")).toHaveValue("Subscriptions");
  expect(await dialog.evaluate((d) => d.scrollWidth <= d.clientWidth + 1)).toBe(
    true,
  );
  await page.route(
    "**/api/free/me",
    (r) =>
      r.fulfill({ json: { owner: "other", project: null, username: "other" } }),
    { times: 1 },
  );
  await click("Upload new project");
  await expect(dialog.getByRole("alert")).toContainText(
    "Account or project changed",
  );
  expect(writes()).toEqual([]);
  await click("Check account again");
  await click("Upload new project");
  await expect(dialog).toContainText("Cloud copy verified", { timeout: 30000 });
  await click("Keep working here");
  await expect(row).toHaveText(["Team", "15", "240"]);
  const me = async () => (await ctx.request.get("/api/free/me")).json();
  const { owner, project } = await me();
  const headers = {
    origin: baseURL,
    "x-workspace-owner": owner,
    "x-revision": String(project.revision),
  };
  const original = await (
    await ctx.request.get("/api/free/workspace", { headers })
  ).body();
  await page.setViewportSize({ width: 1360, height: 920 });
  await page
    .getByRole("button", { name: "Switch branch, current branch preview" })
    .click();
  await page.getByRole("menuitem", { name: /^main/ }).click();
  await expect(
    page.getByRole("button", { name: "Switch branch, current branch main" }),
  ).toBeVisible();
  await click("Examples");
  await page.getByRole("menuitem", { name: "Raise Team to $16" }).click();
  await page.getByRole("button", { name: /^Run SQL/ }).click();
  await expect(row).toHaveText(["Team", "15", "240"]);
  await click("Save a cloud copy");
  await expect(dialog).toContainText("24 hours");
  await dialog.getByLabel("Preview name").fill("pr-5");
  await click("Upload private preview");
  await expect(dialog.getByRole("alert")).toContainText("reserved pr- prefix");
  expect(writes()).toEqual(["PUT /api/free/workspace"]);
  await dialog.getByLabel("Preview name").fill("experiment");
  await click("Upload private preview");
  await expect(dialog).toContainText("Cloud copy verified", { timeout: 30000 });
  expect(writes()).toEqual([
    "PUT /api/free/workspace",
    "PUT /api/free/previews/backup",
  ]);
  const preview = (
    await (await ctx.request.get("/api/free/previews", { headers })).json()
  ).previews[0];
  expect(preview.name).toBe("experiment");
  expect((await me()).project.revision).toBe(project.revision);
  await expect(
    (await ctx.request.get("/api/free/workspace", { headers }))
      .body()
      .then((bytes) => bytes.equals(original)),
  ).resolves.toBe(true);
  for (const [branch, copy, price] of [
    ["main", false, 12],
    ["preview", false, 16],
    ["main", true, 16],
  ]) {
    const result = await ctx.request.post(
      copy ? "/api/free/previews/query" : "/api/free/workspace/query",
      {
        headers: {
          ...headers,
          "x-revision": String(copy ? preview.revision : project.revision),
        },
        data: {
          branch,
          sql: "SELECT monthly_usd FROM plans WHERE id=2",
          save: false,
          ...(copy ? { preview: preview.id } : {}),
        },
      },
    );
    expect(result.status()).toBe(200);
    expect((await result.json()).results[0].rows).toEqual([[String(price)]]);
  }
  await click("Keep working here");
  await click("Save a cloud copy");
  await dialog.getByLabel("Preview name").fill("second");
  // Substitute a corrupt readback in this tab only. No success claim or retry.
  await page.route(
    /\/api\/free\/previews\?id=/,
    (r) => r.fulfill({ body: "different" }),
    { times: 1 },
  );
  await click("Upload private preview");
  await expect(dialog.getByRole("alert")).toContainText("Could not verify", {
    timeout: 30000,
  });
  await expect(dialog).not.toContainText("Cloud copy verified");
  await page.keyboard.press("Escape");
  await expect(row).toHaveText(["Team", "15", "240"]);
  expect(writes().length).toBe(3);
  console.log(
    "Mobile playground to project and desktop private preview verified, including changed account, main isolation and no writes before confirmation",
  );
} finally {
  try {
    if (created) await cleanup([ctx], { origin: baseURL }, password);
  } finally {
    await browser.close();
  }
}
