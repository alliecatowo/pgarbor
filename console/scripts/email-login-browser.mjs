// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Runs only against loopback with an in-memory mailbox, database and gateway.
import { fileURLToPath } from "node:url";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import { randomBytes } from "node:crypto";
import { chromium, expect } from "@playwright/test";
import worker from "../free/worker.mjs";
import { db, env } from "./email-login-fixture.mjs";
import { readFileSync } from "node:fs";
await import("../free/prepare-sql.mjs");
const { run } = await import("../free/compute/run.mjs");
const engine = new WebAssembly.Module(
  readFileSync(
    new URL("../free/.wrangler/engine/engine.wasm", import.meta.url),
  ),
);
env.COMPUTE = {
  migrate: (bytes, branch, files) =>
    run(engine, bytes, branch, "", true, undefined, files),
  queryParams: (bytes, branch, sql, params, save) =>
    run(engine, bytes, branch, sql, save, undefined, undefined, params),
  query: (bytes, branch, sql, save, change) =>
    run(engine, bytes, branch, sql, save, change),
};
const inbox = [];
env.ORIGIN = "http://localhost:8149";
env.GATEWAY = randomBytes(32).toString("hex");
env.EMAIL = {
  send: async (message) => inbox.push(message.text.split("\n").at(-1)),
};
env.LOGIN_FROM = "signin@example.org";
const gateway = createServer(async (req, res) => {
  const bytes = [];
  for await (const c of req) bytes.push(c);
  const response = await worker.fetch(
    new Request(env.ORIGIN + req.url, {
      method: req.method,
      headers: req.headers,
      body: bytes.length ? Buffer.concat(bytes) : undefined,
    }),
    env,
  );
  res.writeHead(response.status, {
    ...Object.fromEntries(response.headers),
    "set-cookie": response.headers.getSetCookie(),
  });
  res.end(Buffer.from(await response.arrayBuffer()));
});
gateway.listen(8792, "127.0.0.1");
await once(gateway, "listening");
let next, browser;
try {
  next = spawn(
    process.execPath,
    [
      "node_modules/next/dist/bin/next",
      "start",
      "-H",
      "localhost",
      "-p",
      "8149",
    ],
    {
      stdio: "ignore",
      cwd: new URL("../", import.meta.url),
      env: {
        ...process.env,
        PGARBOR_SURFACE: "site",
        PGARBOR_FREE_GATEWAY: env.GATEWAY,
        PGARBOR_FREE_WORKER: "http://127.0.0.1:8792",
      },
    },
  );
  for (let i = 0; i < 50; i++) {
    const ready = await fetch(env.ORIGIN + "/api/free/providers")
      .then((r) => r.json())
      .catch(() => null);
    if (next.exitCode !== null || i === 49)
      throw Error("Local gateway failed to start");
    if (ready?.email) break;
    await delay(200);
  }
  const feed = () =>
    fetch(env.ORIGIN + "/status.atom", {
      headers: { cookie: "example=private" },
    });
  const unavailable = await feed();
  expect(unavailable.status).toBe(503);
  const checked = Math.floor(Date.now() / 1000);
  db.prepare("INSERT INTO service_report(id,samples) VALUES (1,?)").run(
    JSON.stringify([
      { checked, console: 1, gateway: 1, compute: 1 },
      { checked: checked - 600, console: 1, gateway: 0, compute: 1 },
    ]),
  );
  const result = await feed();
  expect(result.status).toBe(200);
  expect(result.headers.get("content-type")).toContain("application/atom+xml");
  const xml = await result.text();
  expect(xml).toContain("Passed after failure · Cloud gateway");
  expect(xml).toContain("Check failed · Cloud gateway");
  expect(xml.includes(env.GATEWAY)).toBe(false);
  db.exec("DELETE FROM service_report");
  console.log(
    "Atom feed unavailable, failure and passing sample checks passed",
  );
  // Exercise real Next routing and gateway isolation in the CI browser.
  for (const [script, ...args] of [
    ["pilot-interest-check.mjs"],
    ["pilot-browser.mjs"],
    ["project-import-check.mjs"],
    ["cloud-sql-check.mjs"],
    ["free-check.mjs"],
    ["account-recovery-browser.mjs"],
    ["cloud-recovery-check.mjs", "--history"],
    ["cloud-recovery-check.mjs", "--app"],
    ["cloud-teams-check.mjs", "--reviews"],
    ["cloud-teams-check.mjs", "--editing"],
    ["cloud-teams-check.mjs", "--sso"],
    ["cloud-metrics-check.mjs"],
    ["cloud-onboarding.mjs"],
    ["cloud-starters.mjs"],
    ["signup-check.mjs"],
    ["playground-copy-check.mjs"],
    ["public-recovery-drill.mjs"],
  ]) {
    const drill = spawn(
      process.execPath,
      [fileURLToPath(new URL(script, import.meta.url)), env.ORIGIN, ...args],
      { stdio: "inherit" },
    );
    if ((await once(drill, "exit"))[0] !== 0) throw Error(script + " failed");
    // Independent test suites share one loopback IP and an in-memory DB.
    // Keep the real throttle active within each suite.
    db.exec('DELETE FROM "rateLimit"');
  }
  browser = await chromium.launch({
    channel: process.env.CHROME_CHANNEL || "chrome",
  });
  const page = await browser.newPage({
    baseURL: env.ORIGIN,
    viewport: { width: 320, height: 844 },
  });
  page.setDefaultTimeout(10000);
  const password = randomBytes(18).toString("hex");
  const email = "test@example.com";
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  const follow = async (name) => {
    expect(inbox.length).toBe(1);
    const url = inbox.shift();
    expect(new URL(url).origin).toBe(env.ORIGIN);
    await page.goto(url);
    await page.getByRole("button", { name, exact: true }).waitFor();
    expect(page.url()).toBe(env.ORIGIN + "/console/mail");
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(320);
    await click(name);
  };
  await page.goto("/console");
  await page.getByLabel("Username").fill("maple");
  await page.getByLabel("Password", { exact: true }).fill(password);
  await click("Create free account");
  await click("Account security");
  await page.getByLabel("Sign-in email").fill(email);
  await page.getByLabel("Confirm password for email sign-in").fill(password);
  await click("Send confirmation email");
  await page.getByText(/Open the confirmation email/).waitFor();
  await follow("Confirm sign-in address");
  await page.getByText(/Sign-in address confirmed/).waitFor();
  await page.goto("/console");
  await click("Sign out");
  await page.getByText("Sign in with a magic link").click();
  await page.getByLabel("Sign-in email").fill(email);
  await click("Email a sign-in link");
  await page.getByText(/If the address is linked/).waitFor();
  await follow("Continue to console");
  await page.getByText("Signed in as maple").waitFor();
  await click("Account security");
  await page.getByLabel("Confirm password for email sign-in").fill(password);
  page.on("dialog", (dialog) => dialog.accept());
  await click("Remove email sign-in");
  await page.getByText("Email sign-in removed.").waitFor();
  const headers = { origin: env.ORIGIN };
  const account = async (username, userAgent) => {
    const context = await browser.newContext({
      baseURL: env.ORIGIN,
      userAgent,
    });
    const client = context.request;
    const path = username === "maple" ? "sign-in" : "sign-up";
    expect(
      (
        await client.post("/api/free/" + path + "/email", {
          headers,
          data: { username, password },
        })
      ).ok(),
    ).toBe(true);
    return client;
  };
  const firefox = await account(
    "maple",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:120.0) Gecko/20100101 Firefox/120.0",
  );
  const tablet = await account(
    "maple",
    "Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X) AppleWebKit/605.1.15 Version/17.0 Mobile/15E148 Safari/604.1",
  );
  const foreign = await account("cedar", "untrusted-client");
  const inspect = async (client) => {
    const { owner } = await (await client.get("/api/free/me")).json();
    const scoped = { ...headers, "x-workspace-owner": owner };
    const { sessions } = await (
      await client.get("/api/free/security", { headers: scoped })
    ).json();
    return {
      sessions,
      revoke: async (id) =>
        (
          await client.post("/api/free/security/session", {
            headers: scoped,
            data: { id },
          })
        ).status(),
    };
  };
  const { sessions, revoke } = await inspect(page.request);
  expect(sessions).toHaveLength(3);
  for (const s of sessions)
    expect(Object.keys(s).sort()).toEqual([
      "createdAt",
      "current",
      "device",
      "expiresAt",
      "id",
    ]);
  const target = sessions.find((s) => s.device === "Firefox on Windows");
  expect(target).toBeTruthy();
  expect(await revoke(sessions.find((s) => s.current).id)).toBe(400);
  expect(await (await inspect(foreign)).revoke(target.id)).toBe(404);
  expect((await firefox.get("/api/free/me")).status()).toBe(200);
  await click("Refresh sessions");
  await page.getByText("Active sessions (3)").waitFor();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    320,
  );
  await page
    .getByRole("button", { name: /^Sign out Firefox on Windows started/ })
    .click();
  await page.getByText("Active sessions (2)").waitFor();
  expect(await revoke(target.id)).toBe(404);
  expect((await firefox.get("/api/free/me")).status()).toBe(401);
  for (const client of [tablet, foreign, page.request])
    expect((await client.get("/api/free/me")).status()).toBe(200);
  await click("Sign out other sessions");
  await page.getByText("Active sessions (1)").waitFor();
  expect((await tablet.get("/api/free/me")).status()).toBe(401);
  console.log(
    "Mobile device labels, isolated revocation, stale, current and cross-account protection passed",
  );
  console.log(
    "Local mobile signup, email enrollment, confirmed magic link, session and unlink passed",
  );
} finally {
  next?.kill();
  gateway.close();
  await browser?.close();
}
