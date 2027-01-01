// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm, writeFile, readFile } from "node:fs/promises";
import { request } from "node:http";
import { createServer } from "node:https";
import { createServer as socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Client } from "pg";
import { chromium, expect } from "@playwright/test";
import { sandboxFixture } from "./sandbox-check.mjs";
import { checkArchive } from "./stack-archive-check.mjs";
import { ledger } from "./ledger.mjs";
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
  HOME: process.env.HOME,
  PGARBOR_STACK_COMPUTE: "docker",
  PGARBOR_STACK_BUILD: process.env.PGARBOR_STACK_BUILD,
  PGARBOR_BIN: process.env.PGARBOR_BIN,
  PGARBOR_STACK_HOME: dir,
  PGARBOR_STACK_PORT: await freePort(),
  PGARBOR_STACK_DB_PORT: await freePort(),
  NODE_EXTRA_CA_CERTS: file("kc.pem"),
};
let browser, provider, server, child;
const script = "scripts/stack.mjs";
let output, diagnostics;
function serviceEvents(component, event) {
  return diagnostics.split("\n").filter((line) => {
    try {
      const item = JSON.parse(line);
      return item.component === component && item.event === event;
    } catch {
      return false;
    }
  }).length;
}
function checkPrivateOutput() {
  for (const text of [output, diagnostics]) {
    expect(text.includes("private_output_fixture")).toBe(false);
    expect(text.includes("lee@example.org")).toBe(false);
    expect(text.includes("postgres://")).toBe(false);
  }
}
async function start(mode = "start") {
  output = diagnostics = "";
  child = spawn(process.execPath, [script, mode], {
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });
  child.stdout.on("data", (chunk) => {
    output += chunk;
  });
  child.stderr.on("data", (chunk) => {
    diagnostics += chunk;
  });
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(Error("Startup timeout")), 180000);
    child.on("exit", () => {
      clearTimeout(timer);
      reject(Error("Startup failed"));
    });
    child.stdout.on("data", () => {
      if (output.includes("Private stack listening")) {
        clearTimeout(timer);
        resolve();
      }
    });
  });
}
async function stop() {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  child.kill("SIGTERM");
  expect((await once(child, "close"))[0]).toBe(0);
  checkPrivateOutput();
  expect(serviceEvents("web", "stopped")).toBe(1);
  expect(serviceEvents("database", "stopped")).toBe(1);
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
      res.once("close", () => {
        if (!res.writableFinished) proxy.destroy();
      });
      proxy.on("error", () => {
        if (res.destroyed) return;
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
    JSON.stringify({
      BETTER_AUTH_URL: origin,
      ...provider.env,
      PGARBOR_ORGANIZATION_CREATORS: "lee@example.org",
    }),
    { mode: 0o600 },
  );
  await start();
  const disk = spawnSync(
    process.execPath,
    ["scripts/recovery-monitor.mjs", "storage-health"],
    { env, encoding: "utf8" },
  );
  const space = JSON.parse(disk.stdout);
  expect(space.storage_unknown).toBe(0);
  expect(disk.status).toBe(space.storage_pressure ? 1 : 0);
  for (const key of ["stack", "data", "wal"]) {
    expect(space[key + "_available_percent"]).toBeGreaterThanOrEqual(0);
    expect(space[key + "_available_bytes"]).toBeGreaterThanOrEqual(0);
  }
  console.log(
    "Running stack home, PostgreSQL data and WAL filesystem probes passed",
  );
  for (const component of ["web", "database", "worker", "runner"])
    await expect.poll(() => serviceEvents(component, "started")).toBe(1);
  for (let attempt = 0; attempt < 2; attempt++) {
    const response = await fetch(
      "http://127.0.0.1:" + env.PGARBOR_STACK_PORT + "/api/output-drill",
      { method: "POST" },
    );
    expect(response.status).toBe(500);
    await response.body?.cancel();
  }
  await expect.poll(() => serviceEvents("web", "diagnostic")).toBe(1);
  checkPrivateOutput();
  browser = await chromium.launch({ channel: "chrome" });
  const context = await browser.newContext({ ignoreHTTPSErrors: true });
  const page = await context.newPage();
  page.setDefaultTimeout(15000);
  await provider.login(page, "lee", origin, true);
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
  // This new organization has no event. The operator must not get a green report
  // or contact Stripe for an unverified mapping.
  const sandboxFile = file("stripe-sandbox.json");
  await writeFile(sandboxFile, sandboxFixture(id.split(" · ")[1]), {
    mode: 0o600,
  });
  try {
    for (const command of [
      "reconcile-sandbox",
      "reconcile-invoices",
      "reconcile-cycles",
      "reconcile-payments",
      "reconcile-balances",
    ]) {
      const check = spawnSync(process.execPath, [script, command], {
        env: { ...env, HOME: dir },
        encoding: "utf8",
        timeout: 15000,
      });
      expect(check.status).toBe(1);
      const result = JSON.parse(check.stdout);
      expect(result.ok).toBe(false);
      expect(result.checks).toEqual([
        { tenant: 1, binding: 1, result: "no_event" },
      ]);
    }
  } finally {
    await rm(sandboxFile);
  }
  console.log(
    "Private stack sandbox check rejected missing subscription history",
  );
  await click("Refresh capacity");
  await click("Enable projects");
  await click("New project");
  await page.getByLabel("Project name").fill("Canopy");
  await click("Queue project");
  const link = page.getByRole("link", { name: "Open in SQL" });
  await expect(link).toBeVisible({ timeout: 30000 });
  const href = await link.getAttribute("href");
  await click("Run on server");
  const dialog = page.getByRole("dialog");
  await expect(
    dialog.getByText("30 of 30 team runs left", { exact: true }),
  ).toBeVisible();
  await expect(dialog.getByRole("meter")).toHaveAttribute("aria-valuenow", "0");
  await dialog.getByRole("button", { name: "Run SQL", exact: true }).click();
  await expect(dialog.getByText("Honeycrisp", { exact: true })).toBeVisible({
    timeout: 25000,
  });
  await expect(
    dialog.getByText("29 of 30 team runs left", { exact: true }),
  ).toBeVisible();
  await expect(dialog.locator("time")).toHaveText(/UTC/);
  await dialog.getByText("Manage monthly cap").click();
  await dialog.getByLabel("Runs per month").fill("1");
  await click("Save cap");
  await expect(dialog.getByText("1 of 1 used")).toBeVisible();
  await expect(
    dialog.getByRole("button", { name: "Run SQL", exact: true }),
  ).toBeDisabled();
  await dialog.getByText("Manage monthly cap").click();
  await page.setViewportSize({ width: 390, height: 850 });
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await page.setViewportSize({ width: 1280, height: 900 });
  const [team, project] = href.split("#snapshot=")[1].split("/");
  const api = origin + "/api/teams/" + team;
  const allowance = () =>
    context.request.get(api + "/query?project=" + project);
  const query = (data, from = origin) =>
    context.request.post(api + "/query?project=" + project, {
      data,
      headers: { origin: from, "content-type": "text/plain;charset=UTF-8" },
    });
  expect((await query("SELECT 1", "https://other.example.org")).status()).toBe(
    403,
  );
  expect((await query("x".repeat(16385))).status()).toBe(413);
  const cap = (limit, revision, from = origin) =>
    context.request.put(api + "/query?project=" + project, {
      data: { limit, revision },
      headers: { origin: from },
    });
  expect((await query("SELECT 1")).status()).toBe(429);
  expect((await cap(10, 1, "https://other.example.org")).status()).toBe(403);
  expect((await cap(-1, 1)).status()).toBe(400);
  expect((await cap(3, 0)).status()).toBe(409);
  expect((await cap(2, 1)).status()).toBe(204);
  const read = "SELECT sum(stock) AS total FROM varieties";
  const lastSlot = await Promise.all([
    query("UPDATE varieties SET stock=0; " + read),
    query("UPDATE varieties SET stock=0; " + read),
  ]);
  expect(lastSlot.map((r) => r.status()).sort()).toEqual([200, 429]);
  expect((await lastSlot.find((r) => r.ok()).json()).rows).toEqual([["0"]]);
  expect((await (await allowance()).json()).monthly.used).toBe(2);
  expect((await cap(5, 2)).status()).toBe(204);
  expect((await (await query(read)).json()).rows).toEqual([["269"]]);
  expect((await query("SELECT * FROM missing_table")).status()).toBe(422);
  const events = await (
    await context.request.get(api + "/activity?category=queries")
  ).json();
  expect(
    events.events.filter((e) => e.action === "query-finished"),
  ).toHaveLength(3);
  expect(events.events.filter((e) => e.action === "query-failed")).toHaveLength(
    1,
  );
  expect(JSON.stringify(events)).not.toContain("missing_table");
  await click("Run on server");
  await expect(dialog.getByText(/Near monthly cap/)).toBeVisible();
  await dialog.getByText("Manage monthly cap").click();
  await click("Remove cap");
  await expect(dialog.getByText(/No monthly cap/)).toBeVisible();
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  console.log(
    "Mobile team cap, last monthly slot, 80 percent warning and removal passed",
  );
  const exact = await query("SELECT 9007199254740993::bigint AS n");
  expect((await exact.json()).rows).toEqual([["9007199254740993"]]);
  const keys = JSON.parse(await readFile(file("keys.json")));
  const admin = new Client({
    host: "127.0.0.1",
    port: Number(env.PGARBOR_STACK_DB_PORT),
    database: "postgres",
    user: "pgarbor_owner",
    password: keys.pgarbor_owner,
  });
  await admin.connect();
  try {
    await admin.query(
      "DO $$ BEGIN RAISE WARNING 'private_output_fixture'; END $$",
    );
    await expect.poll(() => serviceEvents("database", "diagnostic")).toBe(1);
    checkPrivateOutput();
    console.log(
      "Private web and database diagnostics, lifecycle and log isolation passed",
    );
    const usage = await ledger(
      admin,
      id.split(" · ")[1],
      new Date().toISOString().slice(0, 7),
    );
    expect(usage.sql_runs).toBe("5");
    expect(usage.failed_sql_runs).toBe("1");
    expect(usage.unmeasured_sql_runs).toBe("0");
    expect(Number(usage.failed_sql_ms)).toBeGreaterThan(0);
    expect(Number(usage.measured_sql_ms)).toBeGreaterThan(
      Number(usage.failed_sql_ms),
    );
    const monthly = page.getByRole("region", { name: "Monthly usage" });
    const sqlUsage = monthly.getByRole("region", { name: "Server SQL usage" });
    await monthly.getByRole("button", { name: "Refresh usage" }).click();
    await expect(sqlUsage.getByText("5 runs", { exact: true })).toBeVisible();
    await expect(sqlUsage.getByText("1 failed", { exact: true })).toBeVisible();
    await page.setViewportSize({ width: 390, height: 850 });
    const dates = sqlUsage.getByLabel("SQL activity day");
    await dates.selectOption({ index: 1 });
    const selectedDay = await dates.inputValue();
    await expect(sqlUsage.locator("strong")).toBeVisible();
    const dailyCount = await sqlUsage.locator("strong").innerText();
    expect(
      await monthly.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await dates.selectOption("");
    const download = page.waitForEvent("download");
    await monthly.getByText("Usage JSON").click();
    const statement = JSON.parse(
      await readFile(await (await download).path(), "utf8"),
    );
    const { sqlDays } = statement.lines.find(
      (line) => line.project === project,
    );
    const sum = (key) =>
      sqlDays.reduce((n, d) => n + BigInt(d[key]), 0n).toString();
    expect(sum("elapsedMs")).toBe(usage.measured_sql_ms);
    expect(sum("failedMs")).toBe(usage.failed_sql_ms);
    expect(sum("runs")).toBe("5");
    expect(parseInt(dailyCount, 10)).toBe(
      sqlDays.find((d) => d.day === selectedDay).runs,
    );
    expect(JSON.stringify(statement)).not.toContain("missing_table");
    const caps = monthly.getByRole("region", { name: "Team run limits" });
    expect(statement.runLimits).toEqual([
      {
        teamId: team,
        team: expect.any(String),
        limit: null,
        revision: 4,
        used: 5,
      },
    ]);
    expect(statement.canEditLimits).toBe(true);
    await expect(caps).toHaveCount(1);
    const teamRow = caps.locator(":scope > details");
    await expect(teamRow).toHaveCount(1);
    await expect(teamRow.locator("summary")).toContainText("5 runs");
    await teamRow.locator("summary").click();
    await expect(teamRow).toHaveJSProperty("open", true);
    await expect(caps.getByText("#4 · 5 → No cap")).toBeVisible();
    await expect(caps.getByText(/^Actor ID ·/)).toHaveCount(4);
    const actorId = (
      await caps
        .getByText(/^Actor ID ·/)
        .first()
        .innerText()
    ).split(" · ")[1];
    expect(JSON.stringify(statement)).not.toContain(actorId);
    await caps.getByText("Plan remaining runs").click();
    const extra = caps.getByLabel("More runs today (UTC)");
    await extra.fill("-1");
    await expect(
      caps.getByText("Enter whole numbers from 0 to 22,320."),
    ).toBeVisible();
    await extra.fill("1");
    const daily = caps.getByLabel("Runs per day after today");
    if (await daily.count()) await daily.fill("0");
    await expect(caps.getByText("6 runs by month end")).toBeVisible();
    await caps.getByText("Daily totals (UTC)").click();
    const row = caps.getByRole("row").filter({ hasText: "Today" });
    expect(await row.locator("td").allTextContents()).toEqual(["5", "1", "6"]);
    expect(
      await monthly.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await caps.getByRole("button", { name: "Preview 6 as cap" }).click();
    await expect(caps.getByLabel("Runs per month")).toHaveValue("6");
    expect((await (await allowance()).json()).monthly.limit).toBeNull();
    await caps.getByLabel("Runs per month").fill("4");
    await expect(
      caps.getByText("Saving blocks new runs for the rest of this month."),
    ).toBeVisible();
    await caps.getByLabel("Runs per month").fill("6");
    await caps.getByRole("button", { name: "Save cap" }).click();
    await expect(caps.getByText("Near cap", { exact: true })).toBeVisible();
    await expect(caps.getByText("#5 · No cap → 6")).toBeVisible();
    await caps.getByText("Plan remaining runs").click();
    await extra.fill("2");
    if (await daily.count()) await daily.fill("0");
    await expect(
      caps.getByText(/First over cap on .* UTC · 1 more run needed/),
    ).toBeVisible();
    await caps.getByText("Plan remaining runs").click();
    await expect(caps.getByText("Manage monthly cap")).toHaveCount(1);
    await expect(caps.getByText(/^Actor ID ·/)).toHaveCount(5);
    expect((await (await allowance()).json()).monthly.limit).toBe(6);
    expect(
      await monthly.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await caps.getByText("Manage monthly cap").click();
    await caps.getByRole("button", { name: "Remove cap" }).click();
    await expect(caps.getByText("#6 · 6 → No cap")).toBeVisible();
    await caps.locator("summary").first().click();
    await page.setViewportSize({ width: 1280, height: 900 });
    console.log(
      "Owner overview, mobile cap edits, revision history and private export passed",
    );
    const before = await allowance();
    expect(before.headers()["cache-control"]).toContain("no-store");
    expect((await before.json()).used).toBe(5);
    await admin.query("UPDATE member SET role='admin' WHERE role='owner'");
    expect((await (await allowance()).json()).monthly.editable).toBe(false);
    expect((await cap(5, 6)).status()).toBe(404);
    expect(
      (await context.request.get(api + "/run-limits?through=6")).status(),
    ).toBe(404);
    await admin.query("UPDATE member SET role='owner' WHERE role='admin'");
    await admin.query("UPDATE member SET role='member' WHERE role='owner'");
    expect((await allowance()).status()).toBe(404);
    expect((await query(read)).status()).toBe(404);
    await admin.query("UPDATE member SET role='owner' WHERE role='member'");
    // One expired attempt and 24 current attempts leave exactly one slot.
    await admin.query(
      "INSERT INTO pga_events(team,project,actor,action,at) SELECT $1,$2,'test','query-started',now()-CASE WHEN i=1 THEN interval '61 min' ELSE interval '0' END FROM generate_series(1,25) i",
      [team, project],
    );
    await click("Run on server");
    await expect(
      dialog.getByText("1 of 30 team runs left", { exact: true }),
    ).toBeVisible();
    await expect(dialog.getByText(/Near limit/)).toBeVisible();
    const races = await Promise.all([query(read), query(read)]);
    expect(races.map((r) => r.status()).sort()).toEqual([200, 429]);
    const denied = races.find((r) => r.status() === 429);
    expect(Number(denied.headers()["retry-after"])).toBeGreaterThan(0);
    expect(Number(denied.headers()["retry-after"])).toBeLessThanOrEqual(3600);
    const refresh = dialog.getByRole("button", {
      name: "Refresh run allowance",
    });
    await refresh.click();
    await expect(
      dialog.getByText("0 of 30 team runs left", { exact: true }),
    ).toBeVisible();
    await expect(
      dialog.getByRole("button", { name: "Run SQL", exact: true }),
    ).toBeDisabled();
    await admin.query(
      "UPDATE pga_events SET at=now()-interval '61 minutes' WHERE actor='test' AND team=$1",
      [team],
    );
    await refresh.click();
    await expect(
      dialog.getByText("24 of 30 team runs left", { exact: true }),
    ).toBeVisible();
    await expect(
      dialog.getByRole("button", { name: "Run SQL", exact: true }),
    ).toBeEnabled();
    // Observe a real sleeping process and its removal before the 8s deadline.
    const containers = () =>
      execFileSync(
        "docker",
        ["ps", "--filter", "name=pgarbor-query-", "--format", "{{.Names}}"],
        { encoding: "utf8" },
      )
        .trim()
        .split("\n")
        .filter(Boolean);
    const existing = new Set(containers());
    const editor = dialog.getByLabel("SQL query");
    await editor.fill("SELECT pg_sleep(7)");
    await page.setViewportSize({ width: 390, height: 850 });
    await dialog.getByRole("button", { name: "Run SQL", exact: true }).click();
    await expect
      .poll(() => containers().filter((name) => !existing.has(name)).length)
      .toBe(1);
    const job = containers().find((name) => !existing.has(name));
    expect(job).toBeTruthy();
    const busy = await query(read);
    expect(busy.status()).toBe(429);
    expect((await busy.json()).message).toMatch(/Runner busy/);
    expect(containers()).toContain(job);
    expect(
      await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await dialog.getByRole("button", { name: "Stop query" }).click();
    await expect(dialog.getByText(/Stop requested/)).toBeVisible();
    await expect
      .poll(() => containers().includes(job), { timeout: 4500 })
      .toBe(false);
    await expect
      .poll(
        async () =>
          (
            await admin.query(
              "SELECT count(*)::int AS disconnects FROM pga_events WHERE team=$1 AND project=$2 AND action='query-disconnected'",
              [team, project],
            )
          ).rows[0].disconnects,
        { timeout: 3500 },
      )
      .toBe(1);
    const interrupted = await (
      await context.request.get(api + "/activity?category=disconnects")
    ).json();
    expect(interrupted.events).toHaveLength(1);
    expect(interrupted.events[0].action).toBe("query-disconnected");
    expect(interrupted.events[0].ms).toBeGreaterThan(0);
    expect(JSON.stringify(interrupted)).not.toContain("pg_sleep");
    const failures = await (
      await context.request.get(api + "/activity?category=failures")
    ).json();
    expect(
      failures.events.filter((e) => e.action === "query-failed"),
    ).toHaveLength(2);
    expect(
      failures.events
        .filter((e) => e.action === "query-failed")
        .map((e) => e.failure)
        .sort(),
    ).toEqual(["busy", "statement"]);
    expect(interrupted.events[0].failure).toBeNull();
    expect(failures.events.some((e) => e.action === "query-disconnected")).toBe(
      false,
    );
    await expect(
      dialog.getByText("22 of 30 team runs left", { exact: true }),
    ).toBeVisible();
    await editor.fill("SELECT 730 + 1 AS recovered");
    await dialog.getByRole("button", { name: "Run SQL", exact: true }).click();
    await expect(
      dialog.getByRole("cell", { name: "731", exact: true }),
    ).toBeVisible();
    await page.setViewportSize({ width: 1280, height: 900 });
    console.log(
      "Mobile stop removed sleeping container, counted admission and freed runner",
    );
    await dialog.getByRole("button", { name: "Close", exact: true }).click();
    await monthly.getByRole("button", { name: "Refresh usage" }).click();
    await expect(
      sqlUsage.getByText("1 disconnected", { exact: true }),
    ).toBeVisible();
    await expect(sqlUsage.getByText("2 failed", { exact: true })).toBeVisible();
    await expect(
      sqlUsage.getByText("6 succeeded", { exact: true }),
    ).toBeVisible();
    await page.setViewportSize({ width: 390, height: 850 });
    // The synthetic expired admissions can fall in the previous UTC month.
    const afterStop = await ledger(
      admin,
      id.split(" · ")[1],
      new Date().toISOString().slice(0, 7),
    );
    expect(afterStop.disconnected_sql_runs).toBe("1");
    expect(afterStop.disconnected_sql_ms).toBe(
      String(interrupted.events[0].ms),
    );
    expect(afterStop.failed_sql_runs).toBe("2");
    // During the first 61 minutes of a month there are no synthetic runs
    // in this statement. The project row omits the zero unmeasured count.
    const canopy = sqlUsage.locator("li").filter({ hasText: "Canopy" });
    const missing = afterStop.unmeasured_sql_runs;
    expect(["0", "25"]).toContain(missing);
    await expect(canopy).toContainText(
      afterStop.sql_runs +
        " runs · 2 failed · 1 disconnected · " +
        (missing === "0" ? "" : missing + " unmeasured · ") +
        BigInt(afterStop.measured_sql_ms).toLocaleString("en-US") +
        " ms",
    );
    expect(
      await sqlUsage.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await click("Trends");
    await dialog.getByLabel("Trend project").selectOption(project);
    await dialog.getByRole("button", { name: /^SQL outcomes/ }).click();
    await expect(
      dialog.getByText("6 succeeded", { exact: true }),
    ).toBeVisible();
    await expect(dialog.getByText("2 failed", { exact: true })).toBeVisible();
    await expect(
      dialog.getByText("1 disconnected", { exact: true }),
    ).toBeVisible();
    const outcome = dialog.getByLabel("SQL outcome", { exact: true });
    await outcome.selectOption("busy");
    expect(
      await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    const point = dialog.getByRole("button", { name: /Runner busy 1$/ });
    const day = (await point.getAttribute("aria-label")).slice(0, 10);
    await point.click();
    await expect(dialog.getByLabel("Event type")).toHaveValue("busy");
    await expect(dialog.getByLabel("UTC date")).toHaveValue(day);
    await expect(
      dialog.getByRole("combobox", { name: "Project", exact: true }),
    ).toHaveValue(project);
    await expect(dialog.getByText(/Runner busy ·/)).toBeVisible();
    await expect(dialog.getByText(/Statement error ·/)).toHaveCount(0);
    await click("Back to trends");
    await expect(outcome).toHaveValue("busy");
    await dialog.getByRole("button", { name: /^SQL p95/ }).click();
    await expect(dialog.getByText(/6 timed SQL successes/)).toBeVisible();
    await dialog
      .getByRole("listitem")
      .getByRole("button", { name: /SQL p95 .* ms$/ })
      .first()
      .click();
    await expect(dialog.getByLabel("Event type")).toHaveValue("timed");
    await expect(
      dialog.getByText("Server SQL finished", { exact: true }).first(),
    ).toBeVisible();
    await expect(
      dialog.getByText("Server SQL failed", { exact: true }),
    ).toHaveCount(0);
    await page.keyboard.press("Escape");
    console.log(
      "SQL outcome, failure reason and timed success trends drill passed",
    );
    await click("Activity log");
    await dialog.getByLabel("Event type").selectOption("failures");
    await expect(dialog.getByText(/Runner busy ·/)).toBeVisible();
    await expect(dialog.getByText(/Statement error ·/)).toBeVisible();
    await dialog.getByLabel("Event type").selectOption("disconnects");
    await expect(
      dialog.getByText("SQL client disconnected", { exact: true }),
    ).toBeVisible();
    await expect(
      dialog.getByText("Server SQL failed", { exact: true }),
    ).toHaveCount(0);
    await page.keyboard.press("Escape");
    await page.setViewportSize({ width: 1280, height: 900 });
    // Exercise the warning even when the expired attempts all fell in the prior month.
    if (missing === "0") {
      await expect(monthly.getByText(/Plan fit is unknown/)).toHaveCount(0);
      await expect(sqlUsage.getByText(/no recorded outcome/)).toHaveCount(0);
      await admin.query(
        "INSERT INTO pga_events(team,project,actor,action,at) VALUES ($1,$2,'test','query-started',now())",
        [team, project],
      );
      await monthly.getByRole("button", { name: "Refresh usage" }).click();
      await expect(canopy).toContainText("1 unmeasured");
    }
    await expect(monthly.getByText(/Plan fit is unknown/)).toBeVisible();
    await expect(sqlUsage.getByText(/no recorded outcome/)).toBeVisible();
    console.log(
      "SQL project shares, daily mobile view, ledger parity and incomplete timing warning passed",
    );
    console.log(
      "Run allowance, expiry, last-slot contention and retry timing passed",
    );
  } finally {
    await admin.end();
  }

  console.log(
    "Isolated native SQL, discarded writes, bounded input and team activity passed",
  );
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
    JSON.stringify({
      BETTER_AUTH_URL: origin,
      ...provider.env,
      PGARBOR_ORGANIZATION_CREATORS: "",
    }),
  );
  async function openSnapshot() {
    const tab = context.waitForEvent("page");
    await page.locator('a[href="' + href + '"]').click();
    const snapshot = await tab;
    await snapshot.getByRole("button", { name: "Open private branch" }).click();
    await expect(
      snapshot.getByRole("heading", { name: "Canopy.pga" }),
    ).toBeVisible({ timeout: 20000 });
    await snapshot.close();
  }
  await start("export-only");
  await page.goto(origin);
  await click("Teams");
  await expect(
    page.getByText("Export-only mode", { exact: true }),
  ).toBeVisible();
  const policy = await page.request.get(origin + "/api/directory/access");
  expect(await policy.json()).toEqual({
    invitationOnly: true,
    canCreate: false,
  });
  await expect(page.getByLabel("Organization name")).toHaveCount(0);
  await expect(link).toHaveAttribute("href", href);
  for (const name of [
    "New project",
    "Copy",
    "Run on server",
    "CI access",
    "CI paused",
    "Copy CI URL",
  ]) {
    await expect(page.getByRole("button", { name, exact: true })).toHaveCount(
      0,
    );
  }
  await openSnapshot();
  const capacity = spawnSync(
    process.execPath,
    [script, "capacity", id.split(" · ")[1], "2"],
    { env, encoding: "utf8" },
  );
  expect(capacity.status).toBe(1);
  expect(capacity.stderr).toContain("while projects are paused");
  const paused = await context.request.get(api + "/projects");
  const state = await paused.json();
  expect(state.exportOnly).toBe(true);
  expect(state.serverSql).toBe(false);
  expect((await query(read)).status()).toBe(404);
  for (const [method, path, data] of [
    ["POST", "", { name: "During pause", template: "orchard" }],
    ["POST", "", { action: "retry", id: project, generation: 0 }],
    ["PUT", "/activation", {}],
    ["DELETE", "/activation", {}],
  ]) {
    const blocked = await context.request.fetch(api + "/projects" + path, {
      method,
      headers: { origin },
      data,
    });
    expect(blocked.status()).toBe(409);
    expect((await blocked.json()).message).toContain("paused");
  }
  const url = api + "/projects?download=" + project;
  const download = await context.request.get(url);
  expect(download.status()).toBe(200);
  const bytes = await download.body();
  await writeFile(file("paused.pga"), bytes);
  execFileSync(process.env.PGARBOR_BIN, [
    "--json",
    "verify",
    file("paused.pga"),
  ]);
  const signedOut = await browser.newContext({ ignoreHTTPSErrors: true });
  expect((await signedOut.request.get(url)).status()).toBe(401);
  await signedOut.close();
  await stop();
  await start();
  expect(
    (await (await context.request.get(api + "/projects")).json()).exportOnly,
  ).toBe(true);
  expect((await (await context.request.get(url)).body()).equals(bytes)).toBe(
    true,
  );
  await stop();
  await writeFile(
    file("identity.json"),
    JSON.stringify({
      BETTER_AUTH_URL: origin,
      ...provider.env,
      PGARBOR_ORGANIZATION_CREATORS: "lee@example.org",
    }),
  );
  await start("resume");
  expect(
    (await (await context.request.get(api + "/projects")).json()).serverSql,
  ).toBe(true);
  console.log(
    "Export-only mode, blocked changes, verified download, persistent pause and resume passed",
  );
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
    inspect: async (label, restored = false) => {
      await page.setViewportSize({ width: 390, height: 850 });
      await click("Refresh projects");
      const summary = page.locator("summary").filter({ hasText: label });
      await expect(summary).toBeVisible();
      if ((await summary.evaluate((el) => el.parentElement.open)) === false)
        await summary.click();
      const panel = page.locator("details").filter({ has: summary });
      await expect(panel.getByText("Last check")).toBeVisible();
      await expect(panel.getByText("Canopy", { exact: true })).toBeVisible();
      expect(
        await panel.evaluate((el) => el.scrollWidth <= el.clientWidth),
      ).toBe(true);
      const proof = panel.getByText("Restore tested", { exact: true });
      if (restored) await expect(proof).toBeVisible();
      else await expect(proof).toHaveCount(0);
      const request = panel.getByRole("button", {
        name: "Save recovery request for Canopy",
      });
      if (label === "Backup verified") {
        const pending = page.waitForEvent("download");
        await request.click();
        const path = await (await pending).path();
        const details = JSON.parse(await readFile(path, "utf8"));
        expect(details.origin).toBe(origin);
        expect(details.team).toBe(team);
        expect(details.project).toBe(project);
        expect(details.organization).toBe(id.split(" · ")[1]);
        await writeFile(file("project-request.json"), JSON.stringify(details), {
          mode: 0o600,
        });
      } else await expect(request).toHaveCount(0);
      await page.setViewportSize({ width: 1280, height: 900 });
      if (label === "Backup verified" && !restored) {
        await click("New project");
        await page.getByLabel("Project name").fill("After archive");
        await click("Queue project");
        await expect(
          page.getByText("Partial backup", { exact: true }),
        ).toBeVisible({ timeout: 30000 });
        await expect(page.getByText("1 of 2 included")).toBeVisible();
        await expect(
          page.getByRole("button", {
            name: "Save recovery request for After archive",
          }),
        ).toHaveCount(0);
        await expect(
          page
            .getByRole("listitem")
            .filter({ hasText: "After archive" })
            .getByText("Outside archive"),
        ).toBeVisible();
      }
    },
  });

  const org = id.split(" · ")[1];
  const change = (action) =>
    execFileSync(process.execPath, [script, "organization", org, action], {
      env,
      encoding: "utf8",
    });
  const pauseUrl = origin + "/api/organizations/" + org + "/pause";
  const gate = page.getByRole("region", {
    name: "Organization project access",
  });
  const setMode = (mode, revision, from = origin) =>
    context.request.put(pauseUrl, {
      headers: {
        origin: from,
        "x-pgarbor-mode": mode,
        "x-pgarbor-revision": String(revision),
      },
    });
  expect(
    (await setMode("pause", 0, "https://other.example.org")).status(),
  ).toBe(403);
  await page.setViewportSize({ width: 320, height: 920 });
  await click("Pause projects");
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "Cancel", exact: true })
    .click();
  expect((await allowance()).status()).toBe(200);
  await click("Pause projects");
  await click("Confirm pause");
  await expect(gate.getByText("Export only", { exact: true })).toBeVisible();
  await expect(page.getByText(/paused for this organization/)).toBeVisible();
  expect((await setMode("resume", 0)).status()).toBe(409);
  expect((await query(read)).status()).toBe(404);
  expect((await (await context.request.get(url)).body()).equals(bytes)).toBe(
    true,
  );
  await gate.getByText("Recent owner changes").click();
  await expect(gate.getByText("Paused · You")).toBeVisible();
  expect(await gate.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  await page.setViewportSize({ width: 1280, height: 900 });
  expect(change("status")).toContain("access export-only (owner)");
  expect(change("export-only")).toContain(
    "access export-only (owner and operator)",
  );
  expect(change("status")).toContain("access export-only (owner and operator)");
  expect((await setMode("resume", 1)).status()).toBe(409);
  await click("Refresh project access");
  await expect(gate.getByText(/An operator paused/)).toBeVisible();
  await expect(
    gate.getByRole("button", { name: "Resume projects" }),
  ).toHaveCount(0);
  await click("Refresh projects");
  await expect(page.getByText(/paused for this organization/)).toBeVisible();
  expect((await query(read)).status()).toBe(404);
  await openSnapshot();
  await page.getByLabel("Organization name").fill("Watershed");
  await click("Create");
  const currentId = page.getByText(/^Organization ID ·/);
  await expect(currentId).not.toHaveText(id);
  const otherOrg = (await currentId.innerText()).split(" · ")[1];
  expect(otherOrg).not.toBe(org);
  expect((await context.request.get(pauseUrl)).status()).toBe(404);
  await expect(gate.getByText("Active", { exact: true })).toBeVisible();
  await expect(
    page.getByText("Project access is off for this team.").first(),
  ).toBeVisible();
  execFileSync(process.execPath, [script, "capacity", otherOrg, "1"], {
    env,
    stdio: "inherit",
  });
  await click("Refresh capacity");
  await click("Enable projects");
  await click("New project");
  await page.getByLabel("Project name").fill("Floodplain");
  await click("Queue project");
  await expect(link).toBeVisible({ timeout: 30000 });
  expect((await context.request.get(url)).status()).toBe(404);
  await click("Run on server");
  await dialog.getByRole("button", { name: "Run SQL", exact: true }).click();
  await expect(dialog.getByText("Honeycrisp", { exact: true })).toBeVisible({
    timeout: 25000,
  });
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await click("Fieldwork");
  await expect(currentId).toHaveText(id);
  await expect(page.getByText(/paused for this organization/)).toBeVisible();
  expect((await (await context.request.get(url)).body()).equals(bytes)).toBe(
    true,
  );
  expect(change("active")).toContain("access export-only (owner)");
  expect((await allowance()).status()).toBe(404);
  await click("Refresh project access");
  await click("Resume projects");
  await click("Confirm resume");
  await expect(gate.getByText("Active", { exact: true })).toBeVisible();
  expect(change("status")).toContain("access active");
  await expect(page.getByText(/paused for this organization/)).toHaveCount(0);
  console.log(
    "Owner pause and resume, private export, operator overlap and organization isolation passed",
  );
  await click("Refresh projects");
  await expect(page.getByRole("button", { name: "New project" })).toBeVisible();
  expect((await allowance()).status()).toBe(200);
  console.log(
    "Live organization pause, private export and independent provisioning and SQL passed",
  );
  await openSnapshot();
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
