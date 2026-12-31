// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { checkHealth } from "./health-workflow-check.mjs";
import { checkPatch } from "./repository-setup-check.mjs";
import { cleanup } from "./cloud-test-cleanup.mjs";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import init, {
  exec,
  fork_branch,
  save_image,
} from "../../demo/web/pkg/pgarbor_wasm.js";
const baseURL = process.argv[2] || "http://localhost:8149";
if (!["http://localhost:8149", "https://pgarbor.vercel.app"].includes(baseURL))
  throw Error("Unexpected host");
await init({
  module_or_path: readFileSync(
    new URL("../../demo/web/pkg/pgarbor_wasm_bg.wasm", import.meta.url),
  ),
});
expect(
  JSON.parse(
    exec("CREATE TABLE cloud_test(id int); INSERT INTO cloud_test VALUES (41)"),
  ).ok,
).toBe(true);
expect(JSON.parse(fork_branch("review", "main")).ok).toBe(true);
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
const password = randomBytes(18).toString("hex");
const origin = { origin: baseURL };
const clients = [];
try {
  async function signup() {
    const ctx = await browser.newContext({
      baseURL,
      viewport: { width: 390, height: 844 },
    });
    const api = ctx.request;
    const signup = await api.post("/api/free/sign-up/email", {
      headers: origin,
      data: { username: "sql" + randomBytes(7).toString("hex"), password },
    });
    expect(signup.ok(), "Signup HTTP " + signup.status()).toBe(true);
    clients.push(ctx);
    const { owner } = await (await api.get("/api/free/me")).json();
    const headers = {
      ...origin,
      "x-workspace-owner": owner,
      "x-revision": "0",
      "x-project-name": "Orchard",
    };
    const saved = await api.put("/api/free/workspace", {
      headers,
      data: Buffer.from(save_image()),
    });
    expect(saved.status()).toBe(204);
    headers["x-revision"] = saved.headers()["x-revision"];
    return { ctx, api, headers };
  }
  const { ctx, api, headers } = await signup();
  const other = await signup();
  const page = await ctx.newPage();
  page.setDefaultTimeout(15000);
  page.on("dialog", (d) => d.accept());
  await page.goto("/console");
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  await click("Activity");
  await click("Connect monitoring");
  for (const [link, slug, title] of [
    [
      /Monitor with GitHub Actions/,
      "monitor-with-github-actions",
      "Monitor with GitHub Actions",
    ],
    [/Datadog US1 relay/, "send-metrics-to-datadog", "Send metrics to Datadog"],
    [/Send alerts to Sentry/, "send-alerts-to-sentry", "Send alerts to Sentry"],
  ]) {
    const [guide] = await Promise.all([
      page.waitForEvent("popup"),
      page.getByRole("link", { name: link }).click(),
    ]);
    await expect(guide.locator("#" + slug)).toHaveText(title);
    const destination = new URL(guide.url());
    expect(destination.origin).toBe(baseURL);
    expect(destination.pathname.replace(/\/$/, "")).toBe("/docs/platform");
    expect(destination.hash).toBe("#" + slug);
    await guide.close();
  }
  await page.getByText("Install GitHub health checks").click();
  await checkPatch(page, page.getByRole("dialog"), ["health"]);
  await page.getByLabel("Monitoring password").fill(password);
  await click("Create metrics token");
  const token = await page.getByLabel("New metrics token").inputValue();
  expect(
    await page
      .getByRole("dialog")
      .evaluate((d) => d.scrollWidth <= d.clientWidth + 1),
  ).toBe(true);
  const path = "/api/free/metrics";
  const access = path + "/access";
  const read = (value) =>
    fetch(baseURL + path, {
      headers: { authorization: "Bearer " + value },
      redirect: "error",
    });
  expect((await api.get(path)).status()).toBe(403);
  const res = await read(token);
  expect(res.status).toBe(200);
  expect(res.headers.get("cache-control")).toContain("no-store");
  const output = await res.text();
  for (const secret of [
    token,
    headers["x-workspace-owner"],
    "Orchard",
    "cloud_test",
  ])
    expect(output.includes(secret)).toBe(false);
  expect(output).toContain(
    "pgarbor_cloud_file_bytes " + save_image().length + "\n",
  );
  checkHealth(output);
  console.log(
    "Downloaded health patch applied and the workflow accepted the live metrics sample",
  );
  expect((await read(token)).status).toBe(429);
  const { keys } = await (await api.get(access, { headers })).json();
  expect(keys[0].last_read).toBeTruthy();
  expect(
    (
      await other.api.delete(access, {
        headers: other.headers,
        data: { id: keys[0].id },
      })
    ).status(),
  ).toBe(404);
  const second = await api.post(access, { headers, data: { password } });
  expect(second.status()).toBe(200);
  const rotated = (await second.json()).token;
  expect(
    (await api.post(access, { headers, data: { password } })).status(),
  ).toBe(409);
  await click("Done");
  await click("Revoke");
  await expect(page.getByRole("button", { name: "Revoke" })).toHaveCount(0);
  expect((await read(token)).status).toBe(401);
  // Use the second account to check the hold while the first stays live.
  const grant = await other.api.post("/api/free/sql/access", {
    headers: other.headers,
    data: { password, writable: true },
  });
  expect(grant.status()).toBe(200);
  const { token: sqlToken } = await grant.json();
  const sql = () =>
    fetch(baseURL + "/api/free/sql", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer " + sqlToken,
      },
      body: JSON.stringify({ sql: "SELECT id FROM cloud_test" }),
    });
  expect((await sql()).status).toBe(200);
  const protectedPage = await other.ctx.newPage();
  await protectedPage.setViewportSize({ width: 320, height: 840 });
  await protectedPage.goto("/console");
  const press = (name) =>
    protectedPage.getByRole("button", { name, exact: true }).click();
  const dialog = protectedPage.getByRole("dialog");
  const control = async (mode) => {
    await press(mode + " integrations");
    await protectedPage
      .getByLabel("Confirm integration password")
      .fill(password);
    await press("Confirm " + mode.toLowerCase());
  };
  await press("Integrations");
  await expect(dialog).toContainText("Read and save");
  const [incident] = await Promise.all([
    protectedPage.waitForEvent("popup"),
    dialog.getByRole("link", { name: /Incident response guide/ }).click(),
  ]);
  await expect(
    incident.locator("#pause-integrations-during-an-incident"),
  ).toHaveText("Pause integrations during an incident");
  await incident.close();
  await control("Pause");
  await expect(dialog).toContainText("Paused since");
  expect((await sql()).status).toBe(401);
  const inventory = "/api/free/integrations";
  expect((await api.get(inventory, { headers: other.headers })).status()).toBe(
    409,
  );
  const state = await (await api.get(inventory, { headers })).json();
  expect(state.pause).toBeNull();
  expect(state.apps).toHaveLength(0);
  expect(state.monitoring).toHaveLength(1);
  const newKey = await other.api.post(access, {
    headers: other.headers,
    data: { password },
  });
  expect(newKey.status()).toBe(200);
  const { token: metricsToken, id: metricsId } = await newKey.json();
  expect((await read(metricsToken)).status).toBe(401);
  await protectedPage.reload();
  await press("Integrations paused");
  await expect(dialog).toContainText("2 configured");
  expect(await dialog.evaluate((d) => d.scrollWidth <= d.clientWidth + 1)).toBe(
    true,
  );
  protectedPage.on("dialog", (d) => d.accept());
  await protectedPage
    .getByRole("button", { name: /Revoke Monitoring/ })
    .click();
  await expect(dialog).toContainText("1 configured");
  await control("Resume");
  await expect(dialog).toContainText("External access enabled");
  expect((await sql()).status).toBe(200);
  expect((await read(metricsToken)).status).toBe(401);
  const timeline = "/api/free/security/events";
  const log = await (
    await other.api.get(timeline, { headers: other.headers })
  ).json();
  expect(
    log.events.filter((e) => e.area === "Integrations").map((e) => e.action),
  ).toEqual([
    "Integrations resumed",
    "Monitoring token removed",
    "Monitoring token added",
    "Integrations paused",
    "Project SQL token (read and save) added",
  ]);
  expect(
    log.events.filter((e) => e.ref === metricsId.slice(0, 8)),
  ).toHaveLength(2);
  expect(JSON.stringify(log).includes(metricsToken)).toBe(false);
  expect((await api.get(timeline, { headers: other.headers })).status()).toBe(
    409,
  );
  const separate = await (await api.get(timeline, { headers })).json();
  expect(separate.events.some((e) => e.action === "Integrations paused")).toBe(
    false,
  );
  console.log(
    "Mobile integration pause, refresh, selective revocation, tenant isolation and resume passed",
  );
  if (process.argv.includes("--stack")) {
    expect(baseURL).toBe("https://pgarbor.vercel.app");
    await (await import("./metrics-stack.mjs")).check(rotated);
  } else {
    // Generate real failed calls on the disposable project. No writes.
    for (let i = 0; i < 5; i++) {
      const result = await api.post("/api/free/workspace/query", {
        headers,
        data: {
          branch: "main",
          sql: "SELECT * FROM absent_fixture",
          save: false,
        },
      });
      expect(result.status()).toBe(422);
    }
    const sample = await read(rotated);
    expect(sample.status).toBe(200);
    const text = await sample.text();
    expect(text).toContain("pgarbor_cloud_timed_15m 5\n");
    expect(checkHealth(text, { alarm: true })).toContain(
      "Five or more failures",
    );
    await page.reload();
    await click("Activity");
    const warnings = page.getByRole("region", { name: "Project warnings" });
    await expect(warnings).toContainText("5 failed requests");
    await click("Inspect failed requests");
    const report = page.getByRole("dialog");
    await expect(
      report.locator('[aria-label="Request list"] code'),
    ).toHaveCount(5);
    await expect(report.getByLabel("UTC intervals")).toHaveValue("hour");
    await expect(
      report.getByText(/Failed requests · last 15 minutes/),
    ).toBeVisible();
    expect(
      await report.evaluate((d) => d.scrollWidth <= d.clientWidth + 1),
    ).toBe(true);
    await click("Reset filters");
    await expect(
      report.getByText(/Failed requests · last 15 minutes/),
    ).toHaveCount(0);
    console.log(
      "Project warnings, workflow sample and filtered request IDs passed",
    );
  }
  expect((await api.delete("/api/free/workspace", { headers })).status()).toBe(
    204,
  );
  expect((await read(rotated)).status).toBe(401);
  console.log(
    "Monitoring disclosure, isolation, rotation, revocation and deletion passed",
  );
} finally {
  try {
    await cleanup(clients, origin, password);
  } finally {
    await browser.close();
  }
}
