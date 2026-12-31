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
let created = false;
try {
  const page = await ctx.newPage();
  const username = "maple" + randomBytes(6).toString("hex");
  const button = (name) => page.getByRole("button", { name, exact: true });
  const create = button("Create free account");
  const alert = page.locator("main").getByRole("alert");
  const signup = "**/api/free/sign-up/email";
  let submissions = 0;
  page.on("request", (req) => {
    if (req.url().endsWith("/sign-up/email")) submissions++;
  });
  await page.goto("/console?template=subscriptions");
  await expect(page.getByText(/Selected starter/)).toBeVisible();
  await page.getByLabel("Username").fill(username);
  await page.getByLabel("Password", { exact: true }).fill(password);
  await page.route(
    signup,
    (route) => route.fulfill({ status: 503, json: { code: "pilot_full" } }),
    { times: 1 },
  );
  await create.click();
  await expect(alert).toContainText("free preview is full");
  await expect(
    page.getByRole("link", { name: "Open Subscriptions without an account" }),
  ).toHaveAttribute("href", "/demo?template=subscriptions");
  await page.route(
    signup,
    (route) => route.fulfill({ status: 429, headers: { "retry-after": "2" } }),
    { times: 1 },
  );
  await create.click();
  await expect(page.getByText(/Too many attempts/)).toBeVisible();
  await expect(create).toBeDisabled();
  await expect(create).toBeEnabled({ timeout: 5000 });
  expect(submissions).toBe(2);
  await page.route(signup, (route) => route.abort(), { times: 1 });
  await create.click();
  await expect(alert).toContainText("confirm registration");
  await button("Check my session").click();
  await expect(alert).toContainText("No active session");
  await button("Create an account").click();
  await expect(page.getByLabel("Username")).toHaveValue(username);
  await page.route(
    "**/api/free/me",
    (route) => route.fulfill({ status: 503 }),
    { times: 1 },
  );
  const registered = page.waitForResponse((r) =>
    r.url().endsWith("/sign-up/email"),
  );
  await create.click();
  const response = await registered;
  created = response.ok();
  expect(created, "Signup HTTP " + response.status()).toBe(true);
  await expect(alert).toContainText("Account created");
  await button("Check my session").click();
  await expect(page.getByLabel("Start with")).toHaveValue("subscriptions");
  expect(submissions).toBe(4);
  expect(
    await page.evaluate(() => document.documentElement.scrollWidth),
  ).toBeLessThanOrEqual(320);
  console.log(
    "Mobile signup cooldown, capacity guidance, interrupted response and starter-preserving session recovery passed",
  );
} finally {
  try {
    if (created) await cleanup([ctx], { origin: baseURL }, password);
  } finally {
    await browser.close();
  }
}
