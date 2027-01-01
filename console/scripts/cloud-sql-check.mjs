// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import "./activity-trends-check.mjs";
import { sdkSource } from "../lib/sdk-source.ts";
import { chromium, expect } from "@playwright/test";
import { pasteRepository, checkPatch } from "./repository-setup-check.mjs";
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
const browser = await chromium.launch({ channel: "chrome" });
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
  const query = (
    sql,
    save = false,
    branch = "review",
    client = api,
    h = headers,
  ) =>
    client.post("/api/free/workspace/query", {
      headers: h,
      data: { branch, sql, save },
    });
  const select = "SELECT id FROM cloud_test";
  const write = "UPDATE cloud_test SET id=42; " + select;
  expect((await query(select, false, "review", other.api)).status()).toBe(409);
  const discard = await query(write);
  console.log("Cloud SQL", discard.status());
  expect((await discard.json()).results.at(-1).rows).toEqual([["42"]]);
  expect(
    (
      await query("UPDATE cloud_test SET id=3; SELECT * FROM nonexistent", true)
    ).status(),
  ).toBe(422);
  expect((await query("BEGIN; DELETE FROM cloud_test", true)).status()).toBe(
    422,
  );
  expect((await (await query(select)).json()).results[0].rows).toEqual([
    ["41"],
  ]);
  const page = await ctx.newPage();
  page.setDefaultTimeout(15000);
  page.setDefaultNavigationTimeout(30000);
  page.on("dialog", (d) => d.accept());
  await page.route("**/*.wasm", (route) => route.abort());
  await page.goto("/console");
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  await click("GitHub Actions");
  const repo = page.getByLabel("Repository", { exact: true });
  await page.getByText("Fill from GitHub CLI").click();
  await pasteRepository(repo, "owner/one 1 2\nowner/two 3 4");
  await expect(page.getByText(/Paste one repository/)).toBeVisible();
  await pasteRepository(repo, "alliecatowo/pgarbor\t1421069850\t98134425\n");
  await expect(repo).toHaveValue("alliecatowo/pgarbor");
  await expect(page.getByLabel("Repository ID")).toHaveValue("1421069850");
  await expect(page.getByLabel("Owner ID")).toHaveValue("98134425");
  await page.getByLabel("Account password").fill(password);
  const checks = page.getByRole("checkbox", { name: /Preview SQL checks/ });
  await expect(checks).not.toBeChecked();
  await checks.check();
  await click("Connect repository");
  const id = page.getByLabel("Connection ID");
  await expect(id).toBeVisible();
  const connection = await id.inputValue();
  const access = "/api/free/github";
  expect((await other.api.get(access, { headers })).status()).toBe(409);
  expect(
    (
      await api.post(access + "/query", {
        headers,
        data: { connection, sql: select },
      })
    ).status(),
  ).toBe(403);
  const connections = async () =>
    (await (await api.get(access, { headers })).json()).connections;
  expect((await connections())[0]).toMatchObject({
    previews: 1,
    preview_checks: 1,
    queries: 0,
    repository: "alliecatowo/pgarbor",
  });
  await page.getByText("Configure PR previews").click();
  await expect(
    page
      .locator("details code")
      .filter({ hasText: "gh variable set PGARBOR_PREVIEWS" }),
  ).toContainText("--repo='alliecatowo/pgarbor'");
  const firstRepo = page.getByRole("region", { name: "alliecatowo/pgarbor" });
  await firstRepo.getByText("Install workflows").click();
  await checkPatch(page, firstRepo, ["preview-event", "preview", "check"]);
  await firstRepo.getByLabel(/Include manual migration imports/).check();
  await checkPatch(page, firstRepo, [
    "preview-event",
    "preview",
    "check",
    "import",
  ]);
  await click("Add repository");
  await expect(checks).not.toBeChecked();
  await page
    .getByLabel("Repository", { exact: true })
    .fill("pgarbor-fixture/web");
  await pasteRepository(
    repo,
    "pgarbor-fixture/web 99999999999999999999 99999999999999999998",
  );
  await expect(page.getByLabel("Repository ID")).toHaveValue(
    "99999999999999999999",
  );
  await expect(page.getByLabel("Owner ID")).toHaveValue("99999999999999999998");
  await page.getByLabel("Account password").fill(password);
  await page.getByRole("checkbox", { name: /PR previews/ }).uncheck();
  await expect(
    page.getByRole("button", { name: "Connect repository" }),
  ).toBeDisabled();
  await expect(checks).toBeDisabled();
  await page.getByRole("checkbox", { name: /SQL access/ }).check();
  await click("Connect repository");
  const second = page.getByRole("region", { name: "pgarbor-fixture/web" });
  await expect(second).toBeVisible();
  await expect(second.getByText("SQL access")).toBeVisible();
  await second
    .getByText("Check main at revision " + headers["x-revision"])
    .click();
  await expect(
    second
      .locator("code")
      .filter({ hasText: "gh workflow run pgarbor-cloud.yml" }),
  ).toHaveText(
    "gh workflow run pgarbor-cloud.yml --repo='pgarbor-fixture/web' --ref main -f connection='" +
      (await second.getByLabel("Connection ID").inputValue()) +
      "' -f revision=" +
      headers["x-revision"],
  );
  await second.getByText("Install workflows").click();
  await checkPatch(page, second, ["cloud"]);
  console.log(
    "Repository import, numeric ID precision, preview checks, optional imports and SQL-only patches passed",
  );
  const repos = await connections();
  expect(repos).toHaveLength(2);
  const web = repos.find((r) => r.repository === "pgarbor-fixture/web");
  expect(web).toMatchObject({ previews: 0, queries: 1 });
  expect(
    (
      await other.api.delete(access, {
        headers: other.headers,
        data: { id: web.id },
      })
    ).status(),
  ).toBe(409);
  expect(
    await page
      .getByRole("dialog")
      .evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
  ).toBe(true);
  await second.getByRole("button", { name: "Revoke access" }).click();
  await expect(second).toHaveCount(0);
  expect((await connections()).map((r) => r.id)).toEqual([connection]);
  console.log(
    "Independent GitHub permissions, repository setup, mobile layout and scoped revocation passed",
  );
  await click("Revoke access");
  await expect(page.getByLabel("Account password")).toBeVisible();
  expect(
    (await (await api.get(access, { headers })).json()).connection,
  ).toBeNull();
  await page.keyboard.press("Escape");
  await click("Cloud SQL");
  const tabEditor = page.getByRole("textbox", {
    name: "SQL query",
    exact: true,
  });
  const testSql = "UPDATE cloud_test SET id=$1::int RETURNING id";
  for (const [params, save] of [
    [[22], false],
    [["22"], true],
  ]) {
    const bad = await api.post("/api/free/workspace/query", {
      headers,
      data: { branch: "main", sql: testSql, params, save },
    });
    expect(bad.status()).toBe(400);
  }
  await tabEditor.fill(testSql);
  await click("Use in app");
  const sdk = page.getByRole("dialog", { name: "Use in app" });
  const parameters = sdk.getByLabel("Parameters (JSON)");
  await parameters.fill("[22]");
  await expect(sdk.getByRole("button", { name: "Test query" })).toBeDisabled();
  await parameters.fill('["22"]');
  await click("Test query");
  await expect(sdk.locator("td").first()).toHaveText("22");
  await expect(sdk.getByText(/Changes discarded/)).toBeVisible();
  const bindings = ["O'Brien · 🌳", null];
  await parameters.fill(JSON.stringify(bindings));
  await expect(sdk.locator("td")).toHaveCount(0);
  for (const language of ["node", "python", "go", "rust", "vercel"]) {
    await sdk.getByLabel("Server SDK").selectOption(language);
    const [download] = await Promise.all([
      page.waitForEvent("download"),
      click("Download code"),
    ]);
    expect(readFileSync(await download.path(), "utf8")).toBe(
      sdkSource(language, "main", testSql, bindings),
    );
    await download.delete();
    expect(await sdk.evaluate((d) => d.scrollWidth <= d.clientWidth + 1)).toBe(
      true,
    );
  }
  await click("Choose app connection");
  await expect(sdk.getByText(/No matching connection/)).toBeVisible();
  const grantEndpoint = "/api/free/sql/access";
  const issue = async (branch) => {
    const res = await api.post(grantEndpoint, {
      headers,
      data: { password, access: { branch, writable: false } },
    });
    expect(res.status()).toBe(200);
    return res.json();
  };
  const allowed = await issue("main"),
    excluded = await issue("review");
  await click("Refresh connections");
  const picker = sdk.getByLabel("Matching connections");
  await expect(picker.locator("option")).toHaveCount(2);
  await picker.selectOption(allowed.id);
  const code = sdk.getByLabel("Server example");
  for (const language of ["node", "python", "go", "rust"]) {
    await sdk.getByLabel("Server SDK").selectOption(language);
    expect((await code.innerText()).includes(allowed.token)).toBe(false);
    await expect(code).toHaveText(
      sdkSource(language, "main", testSql, bindings, {
        id: allowed.id,
        target: "project",
        branch: "main",
        writable: false,
        vercel: false,
      }),
    );
  }
  for (const { id } of [allowed, excluded])
    expect(
      (await api.delete(grantEndpoint, { headers, data: { id } })).status(),
    ).toBe(204);
  await click("Refresh connections");
  await expect(sdk.getByText(/No matching connection/)).toBeVisible();
  await expect(code).toHaveCount(0);
  await click("Use generic example");
  await expect(code).toBeVisible();
  await page.keyboard.press("Escape");
  await click("Use in app");
  await expect(parameters).toHaveValue("");
  await page.keyboard.press("Escape");
  console.log(
    "Bound query test, blocked writes, invalid values, cleared inputs and five code downloads passed",
  );
  await tabEditor.fill(select);
  await click("Run");
  await expect(page.locator("td").first()).toHaveText("41");
  await click("Duplicate tab");
  await expect(tabEditor).toHaveText(select);
  await expect(page.locator("td")).toHaveCount(0);
  await page.getByLabel("Cloud branch").selectOption("review");
  await tabEditor.fill("SELECT 28");
  await click("Run");
  await expect(page.locator("td").first()).toHaveText("28");
  await click("Query 1 · main");
  await expect(tabEditor).toHaveText(select);
  await expect(page.getByLabel("Cloud branch")).toHaveValue("main");
  await expect(page.locator("td").first()).toHaveText("41");
  await click("Query 2 · review");
  await expect(page.locator("td").first()).toHaveText("28");
  await expect(page.getByLabel("Cloud branch")).toHaveValue("review");
  await tabEditor.press("ControlOrMeta+z");
  await expect(tabEditor).toHaveText(select);
  await expect(page.getByText("Last run · SELECT 28")).toBeVisible();
  await tabEditor.press("ControlOrMeta+Shift+z");
  await expect(tabEditor).toHaveText("SELECT 28");
  const fork = (client, h, sql = "") =>
    client.post("/api/free/workspace/query", {
      headers: h,
      data: {
        branch: "review",
        sql,
        save: true,
        change: { kind: "fork", name: "canary" },
      },
    });
  expect((await fork(other.api, headers)).status()).toBe(409);
  expect((await fork(api, headers, write)).status()).toBe(400);
  await click("New snapshot");
  await page.getByLabel("Snapshot name").fill("before-update");
  await click("Save snapshot");
  await expect(page.getByText("Saved before-update on review")).toBeVisible();
  await click("Query 1 · main");
  await expect(page.getByText(/Database changed. Run again/)).toBeVisible();
  await expect(page.locator("td")).toHaveCount(0);
  await click("Query 2 · review");
  await expect(tabEditor).toHaveText("SELECT 28");
  console.log(
    "Independent tab branches, drafts, results and stale result invalidation passed",
  );
  expect((await fork(api, headers)).status()).toBe(409);
  await tabEditor.click();
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.insertText(write);
  await click("Run & save");
  await expect(page.locator("td").first()).toHaveText("42");
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= innerWidth,
    ),
  ).toBe(true);
  expect((await query(write, true)).status()).toBe(409);
  await click("New branch");
  await page.getByLabel("Branch name", { exact: true }).fill("review");
  await expect(page.getByText("That branch already exists.")).toBeVisible();
  await page.getByLabel("Branch name", { exact: true }).fill("canary");
  await click("Create branch");
  await expect(page.getByLabel("Cloud branch")).toHaveValue("canary");
  await expect(tabEditor).toContainText("UPDATE cloud_test");
  await click("Restore before-update from review");
  await page.getByLabel("Recovery branch name").fill("rollback");
  await click("Restore and switch");
  await expect(page.getByLabel("Cloud branch")).toHaveValue("rollback");
  await page.reload();
  await click("Cloud SQL");
  await expect(
    page.getByRole("button", { name: "Restore before-update from review" }),
  ).toBeVisible();
  await page.getByLabel("Cloud branch").selectOption("rollback");
  await tabEditor.click();
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.insertText(select);
  await click("Run");
  await expect(page.locator("td").first()).toHaveText("41");
  const me = await (await api.get("/api/free/me")).json();
  expect(me.history).toHaveLength(2);
  headers["x-revision"] = String(me.project.revision);
  expect(
    (await (await query(select, false, "canary")).json()).results[0].rows,
  ).toEqual([["42"]]);
  expect(
    (await query(select, false, "canary", other.api, other.headers)).status(),
  ).toBe(422);
  expect((await (await query(select)).json()).results[0].rows).toEqual([
    ["42"],
  ]);
  expect(
    (await (await query(select, false, "main")).json()).results[0].rows,
  ).toEqual([["41"]]);
  expect(
    (
      await (
        await query(select, false, "review", other.api, other.headers)
      ).json()
    ).results[0].rows,
  ).toEqual([["41"]]);
  const endpoint = "/api/free/activity";
  expect((await other.api.get(endpoint, { headers })).status()).toBe(409);
  const summary = await (await api.get(endpoint, { headers })).json();
  expect(summary.events.filter((e) => e.outcome === "failed")).toHaveLength(2);
  expect(
    summary.events.filter((e) => e.operation === "fork" && e.outcome === "ok"),
  ).toHaveLength(1);
  expect(summary.events.every((e) => Number.isInteger(e.elapsed))).toBe(true);
  expect(summary.events[0].rows).toBe(1);
  for (const e of summary.events)
    expect(Object.keys(e).sort()).toEqual([
      "cpuMs",
      "elapsed",
      "operation",
      "outcome",
      "requestId",
      "rows",
      "source",
      "started",
    ]);
  expect(JSON.stringify(summary)).not.toMatch(
    /cloud_test|review|before-update|nonexistent|Orchard/,
  );
  await click("Activity");
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByText(summary.used + " / 120")).toBeVisible();
  expect(await dialog.evaluate((d) => d.scrollWidth <= d.clientWidth)).toBe(
    true,
  );
  const metric = dialog.getByLabel("Chart metric");
  const period = dialog.getByLabel("UTC intervals");
  const operation = dialog.getByRole("combobox", {
    name: "Operation",
    exact: true,
  });
  await period.selectOption("hour");
  const chart = dialog.getByRole("region", { name: "Activity trends" });
  await expect(chart.getByRole("group").getByRole("button")).toHaveCount(12);
  await operation.selectOption("fork");
  await metric.selectOption("p95");
  const forkEvent = summary.events.find((e) => e.operation === "fork");
  await chart
    .getByRole("button", {
      name: "Inspect peak · " + forkEvent.elapsed + " ms",
      exact: true,
    })
    .click();
  await expect(
    dialog.getByText(forkEvent.requestId, { exact: true }),
  ).toBeVisible();
  await expect(dialog.locator('[aria-label="Request list"] code')).toHaveCount(
    1,
  );
  await period.selectOption("week");
  await expect(chart.getByRole("group").getByRole("button")).toHaveCount(7);
  await expect(dialog.getByText("All intervals")).toHaveCount(0);
  await metric.selectOption("cpu");
  await expect(
    chart.getByRole("group", { name: "Total CPU by UTC interval" }),
  ).toBeVisible();
  await operation.selectOption("");
  await metric.selectOption("rate");
  await expect(
    chart.getByRole("button", { name: /Inspect peak/ }),
  ).toBeVisible();
  expect(await dialog.evaluate((d) => d.scrollWidth <= d.clientWidth + 1)).toBe(
    true,
  );
  await click("Reset filters");
  await expect(metric).toHaveValue("requests");
  await expect(period).toHaveValue("day");
  console.log(
    "Activity peak, request drilldown, metric and operation filters passed",
  );
  const lookup = discard.headers()["x-pgarbor-request-id"];
  expect(lookup).toMatch(/^[0-9a-f]{32}$/);
  const input = dialog.getByLabel("Request ID or run URL", { exact: true });
  await click("Find this tab’s last run");
  const lastId = await input.inputValue();
  expect(lastId).toMatch(/^[0-9a-f]{32}$/);
  await expect(dialog.getByText(lastId, { exact: true })).toBeVisible();
  expect(summary.events.find((e) => e.requestId === lastId)?.operation).toBe(
    "run",
  );
  await input.fill(lookup.toUpperCase());
  await expect(dialog.getByText(lookup, { exact: true })).toBeVisible();
  await expect(dialog.locator("code").filter({ hasText: lookup })).toHaveCount(
    1,
  );
  const source = dialog.getByRole("combobox", { name: "Source", exact: true });
  await source.selectOption("api");
  await expect(dialog.getByText("No matching requests.")).toBeVisible();
  await source.selectOption("console");
  await input.fill(lookup.slice(0, 16));
  await expect(dialog.getByText(lookup, { exact: true })).toBeVisible();
  await click("Reset filters");
  await dialog.getByLabel("Sort requests").selectOption("elapsed");
  const slowest = Math.max(...summary.events.map((e) => e.elapsed));
  const first = dialog.locator('[aria-label="Request list"] code').first();
  const slowId = await first.textContent();
  expect(summary.events.find((e) => e.requestId === slowId).elapsed).toBe(
    slowest,
  );
  await expect(
    dialog.getByText(summary.events.length + " timed", { exact: true }),
  ).toBeVisible();
  await click("Errors only");
  await expect(dialog.getByText("Failed", { exact: true })).toHaveCount(2);
  await expect(dialog.getByText("Success", { exact: true })).toHaveCount(0);
  const [report] = await Promise.all([
    page.waitForEvent("download"),
    click("Download report"),
  ]);
  const incident = JSON.parse(readFileSync(await report.path(), "utf8"));
  expect(incident.events).toHaveLength(2);
  expect(incident.events.map((e) => e.requestId).sort()).toEqual(
    summary.events
      .filter((e) => e.outcome === "failed")
      .map((e) => e.requestId)
      .sort(),
  );
  expect(Object.keys(incident.events[0]).sort()).toEqual([
    "cpuMs",
    "elapsedMs",
    "operation",
    "outcome",
    "requestId",
    "source",
    "startedAt",
  ]);
  const download = page.waitForEvent("download");
  await click("Export JSON");
  const exported = JSON.parse(
    readFileSync(await (await download).path(), "utf8"),
  );
  // CPU receipts can arrive between the direct read and opening the dialog.
  const stable = (events) => events.map((e) => ({ ...e, cpuMs: null }));
  expect(stable(exported.events)).toEqual(stable(summary.events));
  await click("Refresh");
  await expect(dialog.getByText(summary.used + " / 120")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  const rewind = (branch, label, sequence) =>
    api.post("/api/free/workspace/query", {
      headers,
      data: {
        branch,
        save: true,
        sql: "",
        change: { kind: "rewind", label, sequence },
      },
    });
  expect((await rewind("main", "before-update", "1")).status()).toBe(400);
  // A branch with this name exists, but it is not a snapshot.
  expect((await rewind("review", "canary", "1")).status()).toBe(422);
  expect((await rewind("review", "before-update", "0")).status()).toBe(422);
  await page.getByLabel("Cloud branch").selectOption("review");
  await click("Rewind review to before-update");
  await page.getByLabel("Type review to confirm").fill("main");
  await expect(
    page.getByRole("button", { name: "Rewind and keep backup" }),
  ).toBeDisabled();
  await click("Cancel");
  await click("Rewind review to before-update");
  const field = page.getByLabel("Type review to confirm");
  await expect(field).toHaveValue("");
  await field.fill("review");
  const response = page.waitForResponse(
    (r) =>
      r.url().endsWith("/api/free/workspace/query") &&
      r.request().method() === "POST",
  );
  await click("Rewind and keep backup");
  const saved = await (await response).json();
  expect(saved.backup).toMatch(/^before-rewind-[0-9a-f-]+$/);
  expect(saved.revision).toBe(me.project.revision + 1);
  await expect(
    page.getByText(
      "Rewound review to before-update. Previous state saved on " +
        saved.backup +
        ".",
    ),
  ).toBeVisible();
  await expect(page.getByLabel("Cloud branch")).toHaveValue("review");
  expect((await rewind("review", "before-update", "1")).status()).toBe(409);
  headers["x-revision"] = String(saved.revision);
  for (const [branch, value] of [
    ["review", "41"],
    ["main", "41"],
    ["canary", "42"],
    [saved.backup, "42"],
  ]) {
    const result = await query(select, false, branch);
    expect((await result.json()).results[0].rows).toEqual([[value]]);
  }
  const history = await (await api.get(endpoint, { headers })).json();
  expect(
    history.events.filter(
      (e) => e.operation === "rewind" && e.outcome === "ok",
    ),
  ).toHaveLength(1);
  expect(JSON.stringify(history)).not.toContain(saved.backup);
  console.log(
    "Owner rewind, stale rejection, backup data, sibling branches and private activity passed",
  );
  expect((await api.delete("/api/free/workspace", { headers })).status()).toBe(
    204,
  );
  expect((await api.get(endpoint, { headers })).status()).toBe(404);
  expect(
    (await other.api.get(endpoint, { headers: other.headers })).status(),
  ).toBe(200);
  console.log(
    "Activity filtering, export, ownership, quota and deletion passed",
  );
  console.log(
    "Hosted SQL without browser WASM, discard, atomic failures, commit, fork, snapshot recovery, history, isolation and stale writes passed",
  );
} finally {
  try {
    await cleanup(clients, origin, password);
  } finally {
    await browser.close();
  }
}
