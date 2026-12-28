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
const username = "recover" + randomBytes(6).toString("hex");
const password = randomBytes(18).toString("hex");
const newPassword = randomBytes(18).toString("hex");
let created = false,
  active = password;
const headers = { origin: baseURL };
try {
  const page = await ctx.newPage();
  page.setDefaultTimeout(15000);
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  const fill = (name, value) =>
    page.getByLabel(name, { exact: true }).fill(value);
  await page.goto("/console");
  await fill("Username", username);
  await fill("Password", password);
  await click("Create free account");
  await click("Account security");
  created = true;
  await fill("Confirm password for recovery", password);
  const issued = page.waitForResponse((r) =>
    r.url().endsWith("/api/free/security/recovery"),
  );
  await click("Create recovery code");
  expect((await issued).status()).toBe(200);
  const code = await page
    .getByLabel("Recovery code", { exact: true })
    .inputValue();
  expect(code.length).toBe(69);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    320,
  );
  await click("I saved my code");
  await click("Sign out");
  await click("Forgot password?");
  await fill("Account username", username);
  await fill("Recovery code", code);
  await fill("New password", newPassword);
  await fill("Repeat new password", newPassword);
  const response = page.waitForResponse((r) =>
    r.url().endsWith("/api/free/recover"),
  );
  await click("Reset password");
  expect((await response).status()).toBe(204);
  active = newPassword;
  await page.getByText(/Password reset\. Sign in/).waitFor();
  expect(page.url().includes(code)).toBe(false);
  await fill("Username", username);
  await fill("Password", newPassword);
  await click("Sign in");
  await click("Account security");
  await page.getByText(/No active code/).waitFor();
  console.log("Mobile recovery, signed-out reset and fresh sign-in passed");
} finally {
  try {
    if (created) {
      if (!(await ctx.request.get("/api/free/me")).ok()) {
        await ctx.request.post("/api/free/sign-in/email", {
          headers,
          data: { username, password: active },
        });
      }
      await cleanup([ctx], headers, active);
    }
  } finally {
    await browser.close();
  }
}
