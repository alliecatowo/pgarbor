// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFile } from "node:fs/promises";
import { promisify } from "node:util";
import { execFile } from "node:child_process";
import { connectionCheck } from "../lib/connection-check.ts";
import { expect } from "@playwright/test";
export async function checkApp({ page, api, headers, password, baseURL }) {
  const click = (text) =>
    page.getByRole("button", { name: text, exact: true }).click();
  await click("Connect an app");
  const issue = async (writable) => {
    for (let attempt = 0; attempt < 2; attempt++) {
      const picker = page.getByLabel("Branch access");
      await expect(picker).toHaveValue("main");
      if (writable) {
        await click("Load saved branches");
        await picker.selectOption("review");
        await page.getByLabel("Daily SQL request limit").fill("20");
        await page.getByLabel(/Allow saves/).check();
      } else await picker.selectOption("*");
      await page.getByLabel("SQL token password").fill(password);
      const result = page.waitForResponse(
        (r) =>
          r.request().method() === "POST" &&
          /\/(sql|previews)\/access/.test(r.url()),
      );
      await click("Create SQL token");
      if ((await result).status() !== 429 || attempt) break;
      await page.waitForTimeout(61000);
    }
    const value = await page.getByLabel("New SQL token").inputValue();
    expect(value.startsWith("pgas_")).toBe(true);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBeLessThanOrEqual(320);
    await click("Done");
    return value;
  };
  const url = baseURL + "/api/free/sql";
  const federate = async (preview) => {
    await page.getByLabel("Use Vercel identity").check();
    let reserved;
    if (preview) {
      await expect(
        page.getByRole("button", { name: "Authorize Vercel" }),
      ).toBeDisabled();
      await click("Reserve audience");
      reserved = await page.getByLabel("Reserved audience").inputValue();
      await expect(page.getByLabel("OIDC audience")).toHaveCount(0);
    }
    await page.getByLabel("Team slug").fill("studio");
    await page.getByLabel("Team ID", { exact: true }).fill("team_0123456789");
    await page.getByLabel("Project ID", { exact: true }).fill("prj_0123456789");
    if (preview) await page.getByLabel("Deployment ID").fill("dpl_0123456789");
    await page.getByLabel("SQL token password").fill(password);
    await click("Authorize Vercel");
    const audience = page.getByLabel("OIDC audience");
    await expect(
      page.getByText("Branch · main", { exact: true }),
    ).toBeVisible();
    await expect(audience).toBeVisible();
    if (preview) await expect(audience).toHaveValue(reserved);
    expect(await audience.inputValue()).toMatch(
      /^https:\/\/pgarbor\.vercel\.app\/api\/free\/sql\/[a-f0-9-]{36}$/,
    );
    await expect(page.getByLabel("New SQL token")).toHaveCount(0);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBeLessThanOrEqual(320);
    await click("Revoke");
    await expect(audience).toHaveCount(0);
  };
  await federate(false);
  const read = await issue(false);
  const write = await issue(true);
  await expect(
    page.getByText("0 / 20 requests today", { exact: true }),
  ).toBeVisible();
  await click("Integrations");
  await page.getByText("Change daily limit", { exact: true }).click();
  await page.getByLabel("Daily SQL requests", { exact: true }).fill("17");
  await page.getByLabel("Confirm limit password").fill(password);
  await click("Save daily limit");
  await expect(page.getByText("Daily limit 17", { exact: true })).toBeVisible();
  const item = page.locator("article").filter({ hasText: "Daily limit 17" });
  for (const verb of ["Pause", "Resume"]) {
    await item.getByText(verb + " connection", { exact: true }).click();
    await item.getByLabel("Confirm connection password").fill(password);
    await click("Confirm " + verb.toLowerCase() + " connection");
    await expect(
      item.getByText(
        verb === "Pause" ? "Resume connection" : "Pause connection",
        { exact: true },
      ),
    ).toBeVisible();
  }
  await page.keyboard.press("Escape");
  await expect(
    page.getByText("0 / 17 requests today", { exact: true }),
  ).toBeVisible();
  const sql = "SELECT id FROM cloud_test";
  const call = (token, body = { sql }, extra = {}) =>
    fetch(url, {
      method: "POST",
      redirect: "error",
      headers: {
        authorization: "Bearer " + token,
        "content-type": "application/json",
        ...extra,
      },
      body: JSON.stringify(body),
    });
  const revision = Number(headers["x-revision"]);
  const inspect = (token, extra = {}) =>
    fetch(url + "/connection", {
      redirect: "error",
      headers: { authorization: "Bearer " + token, ...extra },
    });
  const checkDownload = async (token, other, target, expectedRevision) => {
    const res = await inspect(token);
    expect(res.status).toBe(200);
    expect(res.headers.get("cache-control")).toContain("no-store");
    const grant = await res.json();
    expect(grant).toEqual({
      id: expect.any(String),
      target,
      branch: "review",
      writable: true,
      revision: expectedRevision,
      expires: expect.any(Number),
    });
    const panel = page
      .getByText("Can save changes", { exact: true })
      .locator("..")
      .locator("details");
    await panel.locator("summary").click();
    await expect(panel.getByLabel("Grant ID")).toHaveValue(grant.id);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBeLessThanOrEqual(320);
    const download = page.waitForEvent("download");
    await panel.getByRole("button", { name: "Download check.mjs" }).click();
    const file = await download;
    expect(file.suggestedFilename()).toBe("check.mjs");
    const expected = connectionCheck(
      grant.id,
      target === "preview",
      "review",
      true,
      false,
    );
    expect((await readFile(await file.path(), "utf8")) === expected).toBe(true);
    await panel.locator("summary").click();
    // Execute only the locally generated source, never downloaded JavaScript.
    const source = expected.replace(
      "https://pgarbor.vercel.app/api/free/sql",
      url,
    );
    const run = (credential) =>
      promisify(execFile)(
        process.execPath,
        ["--input-type=module", "-e", source, "--", "check.mjs", "--query"],
        { env: { PGARBOR_SQL_TOKEN: credential }, timeout: 50000 },
      );
    await expect(run(other)).rejects.toMatchObject({
      code: 1,
      stderr: expect.stringContaining("Wrong grant or scope"),
    });
    const { stdout } = await run(token);
    expect(stdout.includes(token)).toBe(false);
    expect(stdout).toContain("Query passed on review");
  };
  expect((await inspect(read, { origin: baseURL })).status).toBe(403);
  expect((await inspect(read, { cookie: "x=y" })).status).toBe(403);
  expect((await (await inspect(read)).json()).branch).toBeNull();
  const change = {
    sql: "UPDATE cloud_test SET id=$1::int RETURNING id",
    params: ["76"],
    branch: "review",
    save: true,
    revision,
  };
  await expect(
    page.getByText("Branch · review", { exact: true }),
  ).toBeVisible();
  expect((await call(write)).status).toBe(403);
  expect((await call(write, { ...change, branch: "main" })).status).toBe(403);
  expect((await call(write, { sql, branch: "Review" })).status).toBe(403);
  expect((await call(read, change)).status).toBe(403);
  expect((await call(read, { sql }, { origin: baseURL })).status).toBe(403);
  expect((await call(read, { sql }, { cookie: "x=1" })).status).toBe(403);
  expect((await call(write, { sql, save: true })).status).toBe(400);
  const rows = async (response, value) => {
    expect(response.status).toBe(200);
    const body = await response.json();
    expect(body.results.at(-1).rows).toEqual([[String(value)]]);
    return body;
  };
  await rows(await call(read, { ...change, save: false }), 76);
  await rows(await call(read, { sql, branch: "review" }), 42);
  expect((await call(write, { ...change, params: [76] })).status).toBe(400);
  const failed = await call(write, { ...change, params: [] });
  expect(failed.status).toBe(422);
  const failureId = failed.headers.get("x-pgarbor-request-id");
  expect(failureId).toMatch(/^[0-9a-f]{32}$/);
  const spec = await (await fetch(baseURL + "/openapi.json")).json();
  const example =
    spec.paths["/api/free/sql"].post.requestBody.content["application/json"]
      .example;
  await rows(await call(read, example), 42);
  const note = "O'Brien · 🌳";
  const sample = await call(read, {
    sql: "SELECT $1::text, $2::text",
    params: [note, null],
  });
  expect(sample.status).toBe(200);
  expect((await sample.json()).results[0].rows).toEqual([[note, null]]);
  const response = await call(write, change);
  const saveId = response.headers.get("x-pgarbor-request-id");
  expect(saveId).toMatch(/^[0-9a-f]{32}$/);
  const saved = await rows(response, 76);
  expect(saved.revision).toBe(revision + 1);
  expect((await call(write, change)).status).toBe(409);
  await rows(await call(read, { sql, branch: "review" }), 76);
  await rows(await call(read), 41);
  const events = (
    await (await api.get("/api/free/activity", { headers })).json()
  ).events;
  expect(events.length).toBe(8);
  expect(events.find((e) => e.requestId === failureId)?.outcome).toBe("failed");
  expect(events.find((e) => e.requestId === saveId)?.outcome).toBe("ok");
  expect(new Set(events.map((e) => e.requestId)).size).toBe(8);
  expect(JSON.stringify(events).includes(note)).toBe(false);
  expect(events.every((e) => e.source === "api" && e.client && !e.sql)).toBe(
    true,
  );
  const list = await (
    await api.get("/api/free/sql/access", { headers })
  ).json();
  expect(list.keys.every((k) => k.last_read && !k.token && !k.digest)).toBe(
    true,
  );
  await checkDownload(write, read, "project", saved.revision);
  await page
    .getByText("Can save changes", { exact: true })
    .locator("../..")
    .getByRole("button", { name: "Revoke" })
    .click();
  await expect(page.getByText("Can save changes", { exact: true })).toHaveCount(
    0,
  );
  expect((await call(write)).status).toBe(401);
  expect((await inspect(write)).status).toBe(401);
  await page.keyboard.press("Escape");
  const retained = (
    await (await api.get("/api/free/activity", { headers })).json()
  ).events;
  await click("Activity");
  const activity = page.getByRole("dialog", { name: "Cloud SQL activity" });
  await activity.getByText("App connections (2)", { exact: true }).click();
  const connection = events.find((e) => e.requestId === failureId).client;
  const groups = activity.getByRole("group", { name: "Connection activity" });
  await groups.getByRole("button").filter({ hasText: connection }).click();
  const log = activity.locator('[aria-label="Request list"] code');
  await expect(log).toHaveCount(
    retained.filter((e) => e.client === connection).length,
  );
  await click("Errors only");
  await expect(log).toHaveText([failureId]);
  const [incident] = await Promise.all([
    page.waitForEvent("download"),
    click("Download report"),
  ]);
  const incidentText = await readFile(await incident.path(), "utf8");
  expect(incidentText).not.toContain(connection);
  expect(JSON.parse(incidentText).events.map((e) => e.requestId)).toEqual([
    failureId,
  ]);
  await click("Reset filters");
  await expect(log).toHaveCount(retained.length);
  expect(
    await activity.evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
  ).toBe(true);
  await page.keyboard.press("Escape");
  await click("Access review");
  const access = page.getByRole("dialog", { name: "Access review" });
  const entries = access.getByRole("list", { name: "Project access" });
  await expect(entries).toContainText("Discard only");
  await expect(entries).not.toContainText("Can save");
  await click("Apps");
  await expect(entries.locator("li")).toHaveCount(1);
  await click("Within 24h");
  await expect(entries.locator("li")).toHaveCount(1);
  await click("Save grants");
  await expect(access).toContainText("No matching entries");
  const exportReview = page.waitForEvent("download");
  await click("Export full review");
  const file = await exportReview;
  const report = JSON.parse(await readFile(await file.path(), "utf8"));
  expect(report.grants.length).toBe(1);
  expect(report.grants[0].access).toBe("Discard only");
  expect(JSON.stringify(report).includes(read)).toBe(false);
  await click("All");
  await access.getByLabel("Search access").fill("sql token");
  await expect(entries.locator("li")).toHaveCount(1);
  expect(
    await access.evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
  ).toBe(true);
  await click("Refresh review");
  await expect(entries).toContainText("All branches");
  console.log(
    "Mobile access filters, refresh and full export after revocation passed",
  );
  await page.reload();
  await click("Database previews");
  await page.getByLabel("Preview name").fill("staging");
  await click("Create preview");
  await click("Connect preview app");
  await federate(true);
  const temporary = await issue(false);
  const staging = await issue(true);
  const target = { ...change, revision: 1, params: ["97"] };
  expect((await call(staging)).status).toBe(403);
  expect((await call(staging, { ...target, branch: "main" })).status).toBe(403);
  expect((await call(temporary, target)).status).toBe(403);
  await rows(await call(staging, target), 97);
  expect((await call(staging, target)).status).toBe(409);
  await rows(await call(temporary, { sql, branch: "review" }), 97);
  await rows(await call(read, { sql, branch: "review" }), 76);
  const recent = (
    await (await api.get("/api/free/activity", { headers })).json()
  ).events;
  expect(
    recent.filter(
      (e) =>
        e.preview === "staging" &&
        e.source === "api" &&
        e.client &&
        e.branch === "review" &&
        e.outcome === "ok",
    ),
  ).toHaveLength(2);
  const usage = await (await api.get("/api/free/usage", { headers })).json();
  expect(usage.requests.find((r) => r.scope === "preview")?.requests).toBe(2);
  await checkDownload(staging, temporary, "preview", 2);
  await click("Refresh");
  await expect(page.getByText("2 active app connections")).toBeVisible();
  await click("Delete staging");
  const confirmation = page.getByRole("dialog", { name: "Delete staging?" });
  await expect(confirmation).toContainText("All branches · Read only");
  await expect(confirmation).toContainText("review · Can save");
  expect(
    await confirmation.evaluate((d) => d.scrollWidth <= d.clientWidth + 1),
  ).toBe(true);
  const pending = page.waitForEvent("download");
  await click("Download saved database");
  expect((await pending).suggestedFilename()).toBe("staging.pga");
  await click("Cancel");
  await click("Delete staging");
  await expect(confirmation).toContainText("All branches · Read only");
  const preview = (
    await (await api.get("/api/free/previews", { headers })).json()
  ).previews[0];
  const grants = "/api/free/previews/access?id=" + preview.id;
  const keys = (await (await api.get(grants, { headers })).json()).keys;
  const revoked = await api.delete(grants, {
    headers,
    data: { id: keys.find((k) => !k.writable).id },
  });
  expect(revoked.status()).toBe(204);
  await click("Delete preview");
  await expect(confirmation).toContainText("Preview or access changed");
  await expect(
    confirmation.getByRole("button", { name: "Delete preview" }),
  ).toHaveCount(0);
  await click("Review again");
  await expect(confirmation).toContainText("review · Can save");
  await expect(confirmation).not.toContainText("All branches · Read only");
  await click("Delete preview");
  await expect(page.getByText("0 of 2 active")).toBeVisible();
  expect((await call(temporary)).status).toBe(401);
  expect((await call(staging)).status).toBe(401);
  expect((await inspect(staging)).status).toBe(401);
  console.log(
    "Verified server checks for project, preview, wrong credential, SQL and revocation",
  );
  console.log(
    "Branch picker, main default, explicit wildcard, project and preview scope denial before quota passed",
  );
  console.log(
    "Preview credentials isolated saves, usage, activity, expiry on deletion and project access passed",
  );
  const removed = await api.delete("/api/free/workspace", {
    headers: { ...headers, "x-revision": String(saved.revision) },
  });
  expect(removed.status()).toBe(204);
  expect((await call(read)).status).toBe(401);
  console.log(
    "Mobile app token issuance, discard, saves, revision, activity, revocation and deletion passed",
  );
}
