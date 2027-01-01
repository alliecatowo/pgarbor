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
  const section = page.getByRole("region", { name: "Paid pilot interest" });
  const button = (name) => section.getByRole("button", { name, exact: true });
  const writes = [];
  page.on("request", (r) => {
    if (r.url().endsWith("/pilot-interest") && r.method() === "POST")
      writes.push(r.postDataJSON());
  });
  await page.goto("/pricing/#pilot");
  await button("Manage pilot interest").click();
  await expect(
    section.getByText(/Sign in with a personal account/),
  ).toBeVisible();
  const signup = await ctx.request.post("/api/free/sign-up/email", {
    headers: { origin: baseURL },
    data: { username, password },
  });
  expect(signup.status()).toBeLessThan(300);
  created = true;
  await button("Check account again").click();
  await section.getByLabel("Proposed plan").selectOption("team");
  await section.getByLabel("Billing preference").selectOption("year");
  await section.getByLabel("Main workflow").selectOption("previews");
  expect(writes).toHaveLength(0);
  await button("Save interest").click();
  await expect(section.getByText(/Saved · Team · \$290\/year/)).toBeVisible();
  expect(writes).toEqual([
    {
      action: "save",
      version: null,
      plan: "team",
      term: "year",
      workflow: "previews",
      cents: 29000,
    },
  ]);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    320,
  );
  await page.reload();
  await button("Manage pilot interest").click();
  await expect(button("Withdraw interest")).toBeVisible();
  await page.setViewportSize({ width: 1360, height: 900 });
  await section.getByLabel("Proposed plan").selectOption("builder");
  await section.getByLabel("Billing preference").selectOption("month");
  await button("Update interest").click();
  await expect(
    section.getByText("Saved · Builder · $12/month", { exact: false }),
  ).toBeVisible();
  await button("Withdraw interest").click();
  await expect(section.getByText("Interest withdrawn.")).toBeVisible();
  await button("Check account again").click();
  await expect(button("Save interest")).toBeVisible();
  expect(writes).toHaveLength(3);
  const account = await (await ctx.request.get("/api/free/me")).json();
  expect(account.project).toBeNull();
  const read = await ctx.request.get("/api/free/pilot-interest", {
    headers: { "x-workspace-owner": account.owner },
  });
  expect(await read.json()).toEqual({ interest: null });
  console.log(
    "Mobile opt-in, desktop update, withdrawal and empty account verified",
  );
} finally {
  try {
    if (created) await cleanup([ctx], { origin: baseURL }, password);
  } finally {
    await browser.close();
  }
}
