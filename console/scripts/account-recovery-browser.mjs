// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { randomBytes } from "node:crypto";
import { readFile } from "node:fs/promises";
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
  const summary = page.getByRole("region", { name: "Sign-in and recovery" });
  await expect(summary).toContainText("0 registered");
  await click("Review sessions");
  await expect(page.locator("#security-sessions")).toBeFocused();
  await click("Review recovery");
  await expect(page.locator("#password-recovery")).toBeFocused();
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
  await expect(summary).toContainText("Expires");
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
  await expect(summary).toContainText("None");
  await click("Security history");
  const history = page.getByRole("dialog");
  await expect(
    history.getByText("Password changed", { exact: true }),
  ).toBeVisible();
  await expect(
    history.getByText("Session started", { exact: true }).first(),
  ).toBeVisible();
  await history.getByLabel("Filter security history").selectOption("Identity");
  await expect(
    history.getByText("Session started", { exact: true }),
  ).toHaveCount(0);
  expect(
    await history.evaluate((d) => d.scrollWidth <= d.clientWidth + 1),
  ).toBe(true);
  const [download] = await Promise.all([
    page.waitForEvent("download"),
    history.getByRole("button", { name: /Export JSON/ }).click(),
  ]);
  const raw = await readFile(await download.path(), "utf8");
  await download.delete();
  const report = JSON.parse(raw);
  expect(report.area).toBe("Identity");
  expect(report.events.every((row) => row.area === "Identity")).toBe(true);
  expect(report.events.map((row) => row.action)).toEqual(
    expect.arrayContaining([
      "Password changed",
      "Recovery code added",
      "Recovery code removed",
    ]),
  );
  for (const secret of [username, code, password, newPassword])
    expect(raw.includes(secret)).toBe(false);
  const [guide] = await Promise.all([
    page.waitForEvent("popup"),
    history.getByRole("link", { name: /investigate/ }).click(),
  ]);
  await expect(guide.locator("#review-security-history")).toHaveText(
    "Review security history",
  );
  await guide.close();
  await page.keyboard.press("Escape");
  const cdp = await ctx.newCDPSession(page);
  await cdp.send("WebAuthn.enable");
  await cdp.send("WebAuthn.addVirtualAuthenticator", {
    options: {
      protocol: "ctap2",
      transport: "internal",
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });
  await page.getByLabel("Passkey label (optional)").selectOption("Backup key");
  await click("Add a passkey");
  await expect(summary).toContainText("1 registered", { timeout: 20000 });
  await click("Sign out");
  await click("Sign in with passkey");
  await click("Account security");
  await expect(summary).toContainText("1 registered");
  const key = page
    .getByText("Backup key", { exact: true })
    .filter({ visible: true });
  await expect(key).toBeVisible();
  let prompt = "";
  page.once("dialog", async (d) => {
    prompt = d.message();
    await d.accept();
  });
  await click("Remove");
  await expect(summary).toContainText("0 registered");
  expect(prompt).toContain("Backup key");
  await expect(key).toHaveCount(0);
  console.log(
    "Named passkey enrollment, sign-in, removal and recovery summary passed",
  );
  console.log(
    "Mobile recovery, fresh sign-in, filtered security history and private export passed",
  );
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
