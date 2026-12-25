// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm, writeFile, readFile } from "node:fs/promises";
import { request } from "node:http";
import { createServer } from "node:https";
import { createServer as socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { chromium, expect } from "@playwright/test";
import { checkArchive } from "./stack-archive-check.mjs";
import { keycloak } from "./keycloak.mjs";

const dir = await mkdtemp(join(tmpdir(), "stack-check-"));
const file = (name) => join(dir, name);
async function listen(server) {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return String(server.address().port);
}
async function freePort() {
  const server = socket();
  const port = await listen(server);
  server.close();
  return port;
}
const env = {
  PATH: process.env.PATH,
  PGARBOR_STACK_BUILD: process.env.PGARBOR_STACK_BUILD,
  PGARBOR_BIN: process.env.PGARBOR_BIN,
  PGARBOR_STACK_HOME: dir,
  PGARBOR_STACK_PORT: await freePort(),
  PGARBOR_STACK_DB_PORT: await freePort(),
  NODE_EXTRA_CA_CERTS: file("kc.pem"),
};
let browser, provider, server, child;
const script = "scripts/stack.mjs";
async function start() {
  child = spawn(process.execPath, [script, "start"], {
    env,
    stdio: ["ignore", "pipe", "inherit"],
  });
  child.stdout.pipe(process.stdout);
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(Error("Startup timeout")), 65000);
    child.on("exit", () => {
      clearTimeout(timer);
      reject(Error("Startup failed"));
    });
    child.stdout.on("data", (chunk) => {
      if (chunk.toString().includes("Private stack listening")) {
        clearTimeout(timer);
        resolve();
      }
    });
  });
}
async function stop() {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  child.kill("SIGTERM");
  expect((await once(child, "exit"))[0]).toBe(0);
}
try {
  execFileSync(
    "openssl",
    [
      "req",
      "-newkey",
      "rsa:2048",
      "-nodes",
      "-x509",
      "-days",
      "1",
      "-subj",
      "/CN=localhost",
      "-addext",
      "subjectAltName=IP:127.0.0.1",
      "-keyout",
      file("key"),
      "-out",
      file("cert"),
    ],
    { stdio: "ignore" },
  );
  server = createServer(
    { key: await readFile(file("key")), cert: await readFile(file("cert")) },
    (req, res) => {
      const proxy = request(
        {
          hostname: "127.0.0.1",
          port: env.PGARBOR_STACK_PORT,
          path: req.url,
          method: req.method,
          headers: { ...req.headers, "x-forwarded-proto": "https" },
        },
        (up) => {
          res.writeHead(up.statusCode, up.headers);
          up.pipe(res);
        },
      );
      proxy.on("error", () => {
        res.writeHead(502);
        res.end();
      });
      req.pipe(proxy);
    },
  );
  const origin = "https://127.0.0.1:" + (await listen(server));
  provider = await keycloak(file, origin, "https://localhost");
  await writeFile(
    file("identity.json"),
    JSON.stringify({ BETTER_AUTH_URL: origin, ...provider.env }),
    { mode: 0o600 },
  );
  await start();
  browser = await chromium.launch({ channel: "chrome" });
  const context = await browser.newContext({ ignoreHTTPSErrors: true });
  const page = await context.newPage();
  page.setDefaultTimeout(15000);
  await provider.login(page, "lee");
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).first().click();
  await page.getByLabel("Organization name").fill("Fieldwork");
  await click("Create");
  const id = await page.getByText(/^Organization ID ·/).innerText();
  await expect(
    page.getByText("Project access is off for this team.").first(),
  ).toBeVisible();
  execFileSync(
    process.execPath,
    [script, "capacity", id.split(" · ")[1], "1"],
    { env, stdio: "inherit" },
  );
  await click("Refresh capacity");
  await click("Enable projects");
  await click("New project");
  await page.getByLabel("Project name").fill("Canopy");
  await click("Queue project");
  const link = page.getByRole("link", { name: "Open in SQL" });
  await expect(link).toBeVisible({ timeout: 30000 });
  const href = await link.getAttribute("href");
  await stop();
  await writeFile(
    file("identity.json"),
    JSON.stringify({ BETTER_AUTH_URL: origin, ...provider.second }),
  );
  const mismatch = spawnSync(process.execPath, [script, "start"], {
    env,
    encoding: "utf8",
    timeout: 30000,
    killSignal: "SIGTERM",
  });
  expect(mismatch.status).toBe(1);
  expect(mismatch.stderr).toContain("already bound to a different tenant");
  await writeFile(
    file("identity.json"),
    JSON.stringify({ BETTER_AUTH_URL: origin, ...provider.env }),
  );
  await start();
  await page.goto(origin);
  await click("Teams");
  await expect(link).toHaveAttribute("href", href);
  const downloaded = page.waitForEvent("download");
  await page.getByText("Download", { exact: true }).first().click();
  execFileSync(process.env.PGARBOR_BIN, [
    "--json",
    "verify",
    await (await downloaded).path(),
  ]);
  await expect(page.getByText(/Backup coverage unavailable/)).toBeVisible();
  await checkArchive({
    env,
    file,
    download: await (await downloaded).path(),
    inspect: async (label) => {
      await page.setViewportSize({ width: 390, height: 850 });
      await click("Refresh projects");
      const summary = page.locator("summary").filter({ hasText: label });
      await expect(summary).toBeVisible();
      if (label === "Backup verified") await summary.click();
      const panel = page.locator("details").filter({ has: summary });
      await expect(panel.getByText("Last check")).toBeVisible();
      await expect(panel.getByText("Canopy", { exact: true })).toBeVisible();
      expect(
        await panel.evaluate((el) => el.scrollWidth <= el.clientWidth),
      ).toBe(true);
      await page.setViewportSize({ width: 1280, height: 900 });
      if (label === "Backup verified") {
        await click("New project");
        await page.getByLabel("Project name").fill("After archive");
        await click("Queue project");
        await expect(
          page.getByText("Partial backup", { exact: true }),
        ).toBeVisible({ timeout: 30000 });
        await expect(page.getByText("1 of 2 included")).toBeVisible();
        await expect(
          page
            .getByRole("listitem")
            .filter({ hasText: "After archive" })
            .getByText("Outside archive"),
        ).toBeVisible();
      }
    },
  });

  const tab = context.waitForEvent("page");
  await page.locator('a[href="' + href + '"]').click();
  const snapshot = await tab;
  await snapshot.getByRole("button", { name: "Open private branch" }).click();
  await expect(
    snapshot.getByRole("heading", { name: "Canopy.pga" }),
  ).toBeVisible({ timeout: 20000 });
  console.log(
    "Verified OIDC login, team capacity, worker, restart and persistent project",
  );
} finally {
  await browser?.close();
  server?.close();
  await stop();
  provider?.stop();
  await rm(dir, { recursive: true, force: true });
}
