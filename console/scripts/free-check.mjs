// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { randomBytes } from "node:crypto";
const baseURL = process.argv[2] || "http://localhost:8149";
if (!["http://localhost:8149", "https://pgarbor.vercel.app"].includes(baseURL))
  throw Error("Unexpected test host");
const browser = await chromium.launch({ channel: "chrome" });
try {
  const username = "pga" + randomBytes(6).toString("hex"),
    password = randomBytes(18).toString("hex");
  const context = await browser.newContext({
    baseURL,
    viewport: { width: 390, height: 844 },
  });
  const page = await context.newPage();
  page.setDefaultTimeout(10000);
  const cdp = await context.newCDPSession(page);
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
  page.on("pageerror", (e) =>
    console.log("Browser error", e.message.slice(0, 120)),
  );
  page.on("response", (r) => {
    if (r.url().includes("/api/free"))
      console.log(new URL(r.url()).pathname, r.status());
  });
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  await page.goto("/console");
  await page.getByLabel("Username").fill(username);
  await page.getByLabel("Password", { exact: true }).fill(password);
  await click("Create free account");
  await click("Account security");
  await click("Add a passkey");
  await expect(page.getByText("Passkey added")).toBeVisible();
  await page.getByLabel("Project name").fill("Orchard");
  await click("Create project");
  await expect(page.getByRole("heading", { name: "Orchard" })).toBeVisible();
  const stale = await context.newPage();
  stale.on("pageerror", (error) =>
    console.log("Secondary", error.message.slice(0, 100)),
  );
  stale.setDefaultTimeout(4500);
  await stale.bringToFront();
  stale.on("requestfailed", (r) =>
    console.log("Request failed", new URL(r.url()).pathname),
  );
  await stale.goto("/console");
  await stale.getByRole("button", { name: "Open database" }).click();
  await expect(stale.getByRole("heading", { name: "Orchard" })).toBeVisible();
  await expect(
    stale.getByRole("button", { name: "Save to cloud" }),
  ).toBeEnabled({ timeout: 20000 });
  await page.bringToFront();
  await click("New branch");
  await page.getByLabel("Branch name").fill("release");
  await click("Create branch");
  const run = async (sql) => {
    await page.locator(".cm-content").click();
    await page.keyboard.press("ControlOrMeta+a");
    await page.keyboard.insertText(sql);
    await page.getByRole("button", { name: /Run SQL/ }).click();
  };
  await run(
    "CREATE TABLE apples (id int); INSERT INTO apples VALUES(31); SELECT * FROM apples;",
  );
  await expect(page.locator("td").first()).toHaveText("31");
  await click("Save to cloud");
  await expect(page.getByText("All branches saved")).toBeVisible();
  await stale.bringToFront();
  await stale.getByRole("button", { name: "Save to cloud" }).click();
  await expect(stale.getByText(/cloud copy changed/)).toBeVisible();
  await stale.close();
  await page.bringToFront();
  const data = await (await context.request.get("/api/free/me")).json();
  const other = await browser.newContext({ baseURL });
  const origin = { origin: baseURL };
  expect(
    (
      await other.request.post("/api/free/sign-up/email", {
        headers: origin,
        data: { username: username + "b", password },
      })
    ).ok(),
  ).toBe(true);
  for (const method of ["GET", "DELETE", "PUT"]) {
    const res = await other.request.fetch("/api/free/workspace", {
      method,
      headers: {
        ...origin,
        "x-workspace-owner": data.owner,
        "x-revision": String(data.project.revision),
      },
    });
    expect(res.status()).toBe(409);
  }
  const erase = async (ctx) =>
    expect(
      (
        await ctx.request.post("/api/free/delete-user", {
          headers: origin,
          data: { password },
        })
      ).ok(),
    ).toBe(true);
  for (const [method, path] of [
    ["GET", "security"],
    ["POST", "security/session"],
    ["POST", "revoke-other-sessions"],
    ["POST", "change-password"],
    ["POST", "passkey/delete-passkey"],
  ]) {
    expect(
      (
        await other.request.fetch("/api/free/" + path, {
          method,
          headers: { ...origin, "x-workspace-owner": data.owner },
        })
      ).status(),
    ).toBe(409);
  }
  expect(data.history).toHaveLength(1);
  const historyPath =
    "/api/free/workspace/history?revision=" + data.history[0].revision;
  const ownerHeaders = {
    ...origin,
    "x-workspace-owner": data.owner,
    "x-revision": String(data.project.revision),
  };
  for (const method of ["GET", "POST"]) {
    expect(
      (
        await other.request.fetch(historyPath, {
          method,
          headers: ownerHeaders,
        })
      ).status(),
    ).toBe(409);
    const own = (await (await other.request.get("/api/free/me")).json()).owner;
    expect(
      (
        await other.request.fetch(historyPath, {
          method,
          headers: { ...ownerHeaders, "x-workspace-owner": own },
        })
      ).status(),
    ).toBe(method === "GET" ? 404 : 409);
  }
  await erase(other);
  page.on("dialog", (d) => d.accept());
  await click("Projects");
  await click("Sign out");
  await click("Sign in with passkey");
  await page.getByText("Save history (1)").click();
  const download = page.waitForEvent("download");
  await click("Download");
  const file = await download;
  expect(file.suggestedFilename()).toBe(
    "Orchard-" + data.history[0].revision + ".pga",
  );
  const before = await (
    await context.request.get(historyPath, { headers: ownerHeaders })
  ).body();
  const body = await (
    await context.request.get("/api/free/workspace", { headers: ownerHeaders })
  ).body();
  expect(before.equals(body)).toBe(false);
  await click("Restore");
  await expect(
    page.getByRole("status").filter({ hasText: "Restored all branches" }),
  ).toBeVisible();
  const currentImage = async () =>
    (
      await context.request.get("/api/free/workspace", {
        headers: ownerHeaders,
      })
    ).body();
  expect((await currentImage()).equals(before)).toBe(true);
  expect(
    (
      await context.request.post(historyPath, { headers: ownerHeaders })
    ).status(),
  ).toBe(409);
  await page
    .getByRole("button", { name: "Restore", exact: true })
    .first()
    .click();
  await expect.poll(async () => (await currentImage()).equals(body)).toBe(true);
  expect(
    (
      await context.request.get(historyPath, { headers: ownerHeaders })
    ).status(),
  ).toBe(404);
  await expect(page.getByText("Save history (2)")).toBeVisible();
  await click("Open database");
  await click("Switch branch, current branch main");
  await page.getByRole("menuitem", { name: /^release/ }).click();
  await run("SELECT * FROM apples;");
  await expect(page.locator("td").first()).toHaveText("31");
  await click("Projects");
  await click("Sign out");
  await page.getByLabel("Username").fill(username);
  await page.getByLabel("Password", { exact: true }).fill(password);
  await click("Sign in");
  const second = await browser.newContext({ baseURL });
  const login = async (secret) =>
    second.request.post("/api/free/sign-in/email", {
      headers: origin,
      data: { username, password: secret },
    });
  expect(await (await login(password)).json()).toEqual({ success: true });
  await click("Account security");
  await expect(page.getByText("Active sessions (2)")).toBeVisible();
  const settings = await (
    await context.request.get("/api/free/security", {
      headers: { "x-workspace-owner": data.owner },
    })
  ).json();
  expect(settings.sessions.filter((s) => s.current)).toHaveLength(1);
  for (const session of settings.sessions)
    expect(Object.keys(session).sort()).toEqual([
      "createdAt",
      "current",
      "device",
      "expiresAt",
      "id",
    ]);
  expect(settings.passkeys).toHaveLength(1);
  await click("Sign out other sessions");
  await expect(page.getByText("Active sessions (1)")).toBeVisible();
  expect((await second.request.get("/api/free/me")).status()).toBe(401);
  expect((await login(password)).ok()).toBe(true);
  const replacement = randomBytes(18).toString("hex");
  await page.getByLabel("Current password").fill(password);
  await page.getByLabel("New password").fill(replacement);
  await click("Change password");
  await expect(page.getByText(/Password changed/)).toBeVisible();
  expect((await second.request.get("/api/free/me")).status()).toBe(401);
  // Respect Better Auth's three sign-ins per ten seconds per IP.
  await new Promise((resolve) => setTimeout(resolve, 11000));
  expect((await login(password)).status()).toBe(401);
  expect((await login(replacement)).ok()).toBe(true);
  await click("Remove");
  await expect(page.getByText("Passkey removed")).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Remove", exact: true }),
  ).toHaveCount(0);
  await click("Delete cloud copy");
  await expect(page.getByLabel("Project name")).toBeVisible();
  expect(
    (await (await context.request.get("/api/free/me")).json()).history,
  ).toHaveLength(0);
  await page.getByText("Delete account", { exact: true }).click();
  await page.getByLabel("Confirm password").fill(replacement);
  await click("Delete account permanently");
  await expect(page.getByText("Create free account")).toBeVisible();
  expect((await context.request.get("/api/free/me")).status()).toBe(401);
  console.log(
    "Password signup, passkey, branch persistence, stale write, recovery and undo, history pruning, tenant isolation, session revocation, password rotation, passkey removal and deletion passed",
  );
} finally {
  await browser.close();
}
