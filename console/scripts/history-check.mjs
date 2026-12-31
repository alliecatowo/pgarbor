// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFile } from "node:fs/promises";
import "./branch-compare-check.mjs";
import { expect } from "@playwright/test";
import {
  exec,
  create_snapshot,
  fork_branch,
  switch_branch,
  save_image,
} from "../../demo/web/pkg/pgarbor_wasm.js";

export async function checkHistory({ page, api, headers }) {
  const workspace = "/api/free/workspace";
  const put = async () => {
    const bytes = Buffer.from(save_image());
    const response = await api.put(workspace, { headers, data: bytes });
    expect(response.status()).toBe(204);
    headers["x-revision"] = response.headers()["x-revision"];
    return bytes;
  };
  const ok = (result) => expect(JSON.parse(result).ok).toBe(true);
  ok(exec("INSERT INTO cloud_test VALUES (42),(42)"));
  ok(switch_branch("main"));
  ok(exec("ALTER TABLE cloud_test ADD COLUMN note text"));
  ok(create_snapshot("main", "recent"));
  ok(fork_branch("newer", "main"));
  const source = Number(headers["x-revision"]);
  const original = Buffer.from(
    await (await api.get(workspace, { headers })).body(),
  );
  const current = await put();
  const requests = [];
  page.on("request", (r) => {
    if (r.url().includes("/api/free/workspace")) requests.push(r.method());
  });
  await page.goto("/console");
  await page.getByText("Save history (1)").click();
  await page.getByRole("button", { name: "Compare", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByText("Removed · newer")).toBeVisible({
    timeout: 20000,
  });
  await expect(dialog.getByText(/Removed .*recent/)).toBeVisible();
  await expect(dialog.getByText("Column · cloud_test.note")).toBeVisible();
  await expect(dialog.getByText("Counts only", { exact: true })).toBeVisible();
  await dialog.getByLabel("Compare a shared branch").selectOption("review");
  await expect(dialog.getByText("−2 removed")).toBeVisible();
  await expect(dialog.getByText("3 → 1")).toBeVisible();
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  expect(requests).toEqual(["GET", "GET"]);
  const read = async () =>
    Buffer.from(await (await api.get(workspace, { headers })).body());
  expect((await read()).equals(current)).toBe(true);
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Copy to preview" }).click();
  await expect(dialog.getByLabel("Source save")).toHaveValue(String(source));
  const previews = "/api/free/previews";
  const created = page.waitForResponse((r) =>
    r.url().endsWith(previews + "/history"),
  );
  await dialog.getByRole("button", { name: "Create preview" }).click();
  const result = await created;
  expect(result.status()).toBe(200);
  const { id } = await result.json();
  await expect(
    dialog.getByText("recovery-" + source, { exact: true }),
  ).toBeVisible();
  await expect(
    dialog.getByText("From save " + source, { exact: false }),
  ).toBeVisible();
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  const previewHeaders = { ...headers, "x-revision": "1" };
  const image = await api.get(previews + "?id=" + id, {
    headers: previewHeaders,
  });
  expect((await image.body()).equals(original)).toBe(true);
  const query = async (sql, save = false) => {
    const response = await api.post(previews + "/query", {
      headers: previewHeaders,
      data: { preview: id, branch: "review", sql, save },
    });
    expect(response.status()).toBe(200);
    const data = await response.json();
    previewHeaders["x-revision"] = String(data.revision);
    return data.results.at(-1).rows;
  };
  expect(await query("SELECT id FROM cloud_test")).toEqual([["42"]]);
  await query(
    `UPDATE cloud_test SET id=77; CREATE TABLE "Orders ""international"" fulfillment status by region" ("Vendor name" text NOT NULL); INSERT INTO "Orders ""international"" fulfillment status by region" VALUES ('Maple')`,
    true,
  );
  expect(await query("SELECT id FROM cloud_test")).toEqual([["77"]]);
  expect((await read()).equals(current)).toBe(true);
  const inspect = () =>
    page.getByRole("button", { name: "Compare with project" }).click();
  const comparison = page.getByRole("dialog", { name: "Compare with project" });
  await inspect();
  await expect(comparison.getByRole("alert")).toContainText("could not load", {
    ignoreCase: true,
  });
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Refresh", exact: true }).click();
  await inspect();
  await expect(comparison.getByLabel("Project baseline")).toHaveValue(
    String(source),
  );
  await comparison
    .getByLabel("Compare a shared branch")
    .selectOption("review", { timeout: 30000 });
  await expect(comparison.getByText("−1 removed")).toBeVisible();
  const download = page.waitForEvent("download");
  await comparison.getByRole("button", { name: "Download comparison" }).click();
  const report = JSON.parse(
    await readFile(await (await download).path(), "utf8"),
  );
  expect(report).toMatchObject({
    branch: "review",
    preview: { id, baseline: source, revision: 2 },
  });
  expect(report.rowImpact.tables).toContainEqual(
    expect.objectContaining({ table: "cloud_test", removed: 1, added: 1 }),
  );
  await comparison
    .getByLabel("Project baseline")
    .selectOption(headers["x-revision"]);
  await expect(comparison.getByText("Removed · newer")).toBeVisible();
  await expect(comparison.getByText("Column · cloud_test.note")).toBeVisible();
  expect(
    await comparison.evaluate((el) => el.scrollWidth <= el.clientWidth),
  ).toBe(true);
  await page.keyboard.press("Escape");
  expect((await read()).equals(current)).toBe(true);
  const stale = { ...headers };
  ok(exec("INSERT INTO cloud_test(id) VALUES (99)"));
  const newer = await put();
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Restore", exact: true }).click();
  await expect(page.getByText(/Could not access that save/)).toBeVisible();
  expect((await read()).equals(newer)).toBe(true);
  const copy = (h) =>
    api.post(previews + "/history", {
      headers: h,
      data: { source, name: "again" },
    });
  expect((await copy(stale)).status()).toBe(409);
  ok(exec("INSERT INTO cloud_test(id) VALUES (100)"));
  await put();
  expect((await copy(headers)).status()).toBe(409);
  expect(await query("SELECT id FROM cloud_test")).toEqual([["77"]]);
  await page.reload();
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  await click("Database previews");
  await inspect();
  await expect(comparison).toContainText("no longer in history");
  await expect(comparison.getByLabel("Project baseline")).toHaveValue(
    headers["x-revision"],
  );
  await expect(comparison.getByText("Removed · newer")).toBeVisible();
  await page.keyboard.press("Escape");
  await click("Open preview");
  const catalog = page.getByRole("complementary", { name: "Public schema" });
  await expect(
    catalog.getByRole("button", { name: "Columns of cloud_test" }),
  ).toBeVisible();
  const editor = page.getByLabel("SQL query");
  await editor.fill("SELECT $1::text AS guest, $2::int IS NULL AS empty_value");
  await click("Use in app");
  const sdk = page.getByRole("dialog", { name: "Use in app" });
  await sdk
    .getByLabel("Parameters (JSON)")
    .fill(JSON.stringify(["O'Brien · 🌳", null]));
  await click("Test query");
  await expect(sdk.locator("td").first()).toHaveText("O'Brien · 🌳");
  await expect(sdk.locator("td").last()).toHaveText("t");
  await page.keyboard.press("Escape");
  console.log(
    "Preview SDK query bound Unicode, quotes and NULL on a disposable copy",
  );
  await editor.fill("SELECT * FROM cloud_te");
  await editor.press("End");
  await editor.press("Control+Space");
  await expect(page.locator(".cm-tooltip-autocomplete")).toContainText(
    "cloud_test",
  );
  await editor.press("Escape");
  const branchRequests = [];
  const logQuery = (r) => {
    if (r.url().endsWith("/query")) branchRequests.push(r.method());
  };
  page.on("request", logQuery);
  await click("Branch map");
  await dialog.getByRole("searchbox").fill("review");
  await expect(dialog.getByText("From main", { exact: true })).toBeVisible();
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  await click("Switch to review");
  await expect(page.getByLabel("Cloud branch")).toHaveValue("review");
  await expect(editor).toHaveText("SELECT * FROM cloud_te");
  page.off("request", logQuery);
  expect(branchRequests).toEqual([]);
  await expect(
    catalog.getByRole("button", { name: "Columns of cloud_test" }),
  ).toHaveCount(0);
  await click("Load schema");
  await catalog.getByLabel("Search tables and columns").fill("vendor");
  await expect(catalog.getByText("text · required")).toBeVisible();
  await click(
    'Preview rows from Orders "international" fulfillment status by region',
  );
  await expect(page.locator("td").first()).toHaveText("Maple", {
    timeout: 12000,
  });
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    320,
  );
  await catalog.getByLabel("Search tables and columns").fill("id");
  await expect(catalog.getByText("integer", { exact: true })).toBeVisible();
  await click("Preview rows from cloud_test");
  await expect(page.locator("td").first()).toHaveText("77", { timeout: 12000 });
  await expect(editor).toHaveText("SELECT * FROM cloud_te");
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    320,
  );
  console.log(
    "Saved schema, completion, branch switch, column search and draft-preserving row preview passed",
  );
  const beforeComparison = await api.get(previews + "?id=" + id, {
    headers: previewHeaders,
  });
  expect(beforeComparison.status()).toBe(200);
  const draft =
    "UPDATE cloud_test SET id=id+1; SELECT 1 AS k, id FROM cloud_test";
  await editor.fill(draft);
  await click("Compare branches");
  await expect(dialog.getByLabel("Baseline branch")).toHaveValue("main");
  await click("Run on both");
  await dialog
    .getByLabel("Statement result")
    .selectOption("1", { timeout: 15000 });
  await dialog.getByLabel("Match by").selectOption("0");
  await expect(dialog.getByText("1 changed")).toBeVisible();
  await expect(dialog.locator("mark")).toHaveText(['"42"', '"78"']);
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  await click("Public columns");
  await expect(dialog.locator("mark")).toHaveCount(0);
  await click("Compare columns");
  await expect(dialog.getByText("1 added")).toBeVisible({ timeout: 15000 });
  await expect(dialog.getByText(/Vendor name/)).toBeVisible();
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  await page.keyboard.press("Escape");
  await expect(editor).toHaveText(draft);
  await expect(page.locator("td").first()).toHaveText("77");
  const saved = await api.get(previews + "?id=" + id, {
    headers: previewHeaders,
  });
  expect(saved.status()).toBe(200);
  expect((await saved.body()).equals(await beforeComparison.body())).toBe(true);
  expect(await query("SELECT id FROM cloud_test")).toEqual([["77"]]);
  console.log(
    "Branch comparison with temporary updates, keyed changes and public columns passed",
  );
  await page
    .getByLabel("SQL query")
    .fill(
      "SELECT id, 'O''Brien; $1' AS note FROM cloud_test UNION ALL SELECT 78,NULL UNION ALL SELECT 79, 'omit' ORDER BY id",
    );
  await click("Run");
  await expect(
    page.getByRole("button", { name: "Recover rows" }),
  ).toBeVisible();
  await editor.fill("SELECT * FROM cloud_te");
  await editor.press("End");
  await editor.press("Control+Space");
  await expect(page.locator(".cm-tooltip-autocomplete")).toBeVisible();
  const start = async () => {
    await click("Recover rows");
    await expect(page.locator(".cm-tooltip-autocomplete")).toBeHidden();
    await dialog.getByLabel("Destination branch").selectOption("main");
    await dialog.getByLabel("Table in public").fill("cloud_test");
    await dialog.getByLabel("Recover row 1").check();
    await dialog.getByLabel("Recover row 2").check();
    await expect(dialog.getByText("2 selected · 4 of 128 cells")).toBeVisible();
  };
  await start();
  await dialog
    .getByLabel("Table in public")
    .fill('cloud_test"; DROP TABLE cloud_test; --');
  await click("Check insert locally");
  await expect(dialog.getByRole("alert")).toContainText(
    "matching writable columns",
  );
  await expect(
    dialog.getByRole("button", { name: "Save to project" }),
  ).toHaveCount(0);
  await dialog.getByLabel("Table in public").fill("cloud_test");
  await dialog.getByLabel("New branch name").fill("rescued");
  const baseline = await read();
  await click("Check insert locally");
  await expect(dialog.getByText(/Checked locally/)).toBeVisible({
    timeout: 12000,
  });
  await expect(dialog.getByText("O'Brien; $1", { exact: true })).toBeVisible();
  await expect(dialog.getByText("NULL", { exact: true })).toBeVisible();
  expect((await read()).equals(baseline)).toBe(true);
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  await click("Save to project");
  await expect(
    dialog.getByText(/Saved 2 rows to Orchard .*rescued/),
  ).toBeVisible();
  await page.keyboard.press("Escape");
  const head = await (await api.get("/api/free/me")).json();
  headers["x-revision"] = String(head.project.revision);
  const rows = async (branch) => {
    const result = await api.post(workspace + "/query", {
      headers,
      data: {
        branch,
        save: false,
        sql: "SELECT id,note FROM cloud_test ORDER BY id",
      },
    });
    expect(result.status()).toBe(200);
    return (await result.json()).results[0].rows;
  };
  expect(await rows("main")).toEqual([
    ["41", null],
    ["99", null],
    ["100", null],
  ]);
  expect(await rows("rescued")).toEqual([
    ["41", null],
    ["77", "O'Brien; $1"],
    ["78", null],
    ["99", null],
    ["100", null],
  ]);
  await start();
  await dialog.getByLabel("Create a new branch first").uncheck();
  await click("Check insert locally");
  await expect(dialog.getByText(/Checked locally/)).toBeVisible();
  await click("Save to project");
  await expect(
    dialog.getByText(/Saved 2 rows to Orchard .*main/),
  ).toBeVisible();
  await page.keyboard.press("Escape");
  headers["x-revision"] = String(
    (await (await api.get("/api/free/me")).json()).project.revision,
  );
  expect(await rows("main")).toEqual(await rows("rescued"));
  expect(await query("SELECT id FROM cloud_test")).toEqual([["77"]]);
  await start();
  await click("Check insert locally");
  await expect(dialog.getByText(/Checked locally/)).toBeVisible();
  const concurrent = await api.post(workspace + "/query", {
    headers,
    data: {
      branch: "main",
      save: true,
      sql: "INSERT INTO cloud_test(id) VALUES (101)",
    },
  });
  expect(concurrent.status()).toBe(200);
  headers["x-revision"] = String((await concurrent.json()).revision);
  const latest = await read();
  await click("Save to project");
  await expect(dialog.getByRole("alert")).toContainText(/changed/);
  expect((await read()).equals(latest)).toBe(true);
  console.log(
    "Selected rows, bound text and NULL, branch isolation and stale recovery passed",
  );
  expect(
    (
      await api.delete(previews, { headers: previewHeaders, data: { id } })
    ).status(),
  ).toBe(204);
  console.log(
    "Historical preview preserved original bytes, private edits and source isolation through history pruning",
  );
  console.log(
    "Restore preview checked schema, duplicate rows, snapshots, lost branches, isolation and stale revision rejection",
  );

  const age = await import("age-encryption");
  const identity = await age.generateIdentity();
  const writer = new age.Encrypter();
  writer.addRecipient(await age.identityToRecipient(identity));
  const encrypted = Buffer.from(await writer.encrypt(original));
  let writes = 0,
    leaked = false;
  page.on("request", (r) => {
    if (r.method() === "PUT" && r.url().endsWith(workspace)) writes++;
    if (r.postDataBuffer()?.includes(identity) || r.url().includes(identity))
      leaked = true;
  });
  const replace = dialog.getByRole("button", { name: "Replace all branches" });
  async function loadBackup() {
    await page.reload();
    await page.getByText("Back up & verify", { exact: true }).click();
    await page.getByLabel("Check backup locally").setInputFiles({
      name: "old.pga.age",
      mimeType: "application/octet-stream",
      buffer: encrypted,
    });
    const keyInput = page.getByLabel(/Recovery key for/);
    await expect(keyInput).toBeEnabled();
    await keyInput.setInputFiles({
      name: "private.key",
      mimeType: "text/plain",
      buffer: Buffer.from(identity),
    });
  }
  async function previewBackup() {
    await loadBackup();
    await page.getByRole("button", { name: "Preview backup restore" }).click();
    await expect(dialog.getByText("Removed · rescued")).toBeVisible({
      timeout: 20000,
    });
    const confirmation = dialog.getByLabel("Type Orchard to confirm");
    await confirmation.fill("orchard");
    await expect(replace).toBeDisabled();
    await confirmation.fill("Orchard");
    await expect(replace).toBeEnabled();
    expect(
      await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
  }
  await loadBackup();
  await page.getByText("Restore to preview", { exact: true }).click();
  await page.getByLabel("Backup preview name").fill("archive");
  const upload = page.waitForResponse((r) =>
    r.url().endsWith(previews + "/backup"),
  );
  await click("Upload to preview");
  const uploaded = await upload;
  expect(uploaded.status()).toBe(200);
  const { preview: restored } = await uploaded.json();
  expect(restored.revision).toBe(1);
  await expect(
    page.getByText("Preview verified against your backup."),
  ).toBeVisible();
  const archivedHeaders = { ...headers, "x-revision": "1" };
  const archive = await api.get(previews + "?id=" + restored.id, {
    headers: archivedHeaders,
  });
  expect((await archive.body()).equals(original)).toBe(true);
  await click("Open restored preview");
  await expect(page.getByText(/From uploaded backup/)).toBeVisible();
  await editor.fill("SELECT id FROM cloud_test");
  const run = page.waitForResponse((r) =>
    r.url().endsWith(previews + "/query"),
  );
  await click("Run");
  expect((await (await run).json()).results.at(-1).rows).toEqual([["41"]]);
  await expect(
    page.getByRole("button", { name: "Recover rows" }),
  ).toBeVisible();
  expect((await read()).equals(latest)).toBe(true);
  expect(leaked).toBe(false);
  expect(
    (
      await api.delete(previews, {
        headers: archivedHeaders,
        data: { id: restored.id },
      })
    ).status(),
  ).toBe(204);
  console.log(
    "Encrypted backup verified in private SQL preview without key disclosure or project writes",
  );
  await previewBackup();
  expect(writes).toBe(0);
  const racedSave = await api.post(workspace + "/query", {
    headers,
    data: {
      branch: "main",
      save: true,
      sql: "INSERT INTO cloud_test(id) VALUES (102)",
    },
  });
  expect(racedSave.status()).toBe(200);
  const displaced = String((await racedSave.json()).revision);
  headers["x-revision"] = displaced;
  const preserved = await read();
  await replace.click();
  await expect(dialog.getByRole("alert")).toContainText(
    "compare the backup again",
  );
  expect((await read()).equals(preserved)).toBe(true);
  await previewBackup();
  await replace.click();
  await expect(
    page.getByText("Restored and verified against your backup."),
  ).toBeVisible();
  expect(writes).toBe(2);
  expect(leaked).toBe(false);
  headers["x-revision"] = String(Number(displaced) + 1);
  expect((await read()).equals(original)).toBe(true);
  const undo = await api.get(workspace + "/history?revision=" + displaced, {
    headers,
  });
  expect(undo.status()).toBe(200);
  expect((await undo.body()).equals(preserved)).toBe(true);
  console.log(
    "Encrypted in-place restore, private key isolation, typed confirmation, conflict protection, readback and undo bytes passed",
  );
}
