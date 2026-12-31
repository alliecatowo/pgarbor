// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { cleanup } from "./cloud-test-cleanup.mjs";
import { chromium, expect } from "@playwright/test";
import { randomBytes, createHash } from "node:crypto";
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
  const path = "/api/free/previews";
  const page = await ctx.newPage();
  page.setDefaultTimeout(20000);
  page.on("dialog", (d) => d.accept());
  await page.goto("/console");
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  await click("Database previews");
  await page.getByLabel("Preview name").fill("checkout");
  await click("Create preview");
  const open = page.getByRole("button", { name: "Open preview" });
  await expect(open).toBeVisible();
  const list = async () =>
    (await (await api.get(path, { headers })).json()).previews;
  const [{ id }] = await list();
  const url = path + "?id=" + id;
  expect((await other.api.get(url, { headers: other.headers })).status()).toBe(
    404,
  );
  expect(
    (
      await other.api.delete(path, { headers: other.headers, data: { id } })
    ).status(),
  ).toBe(409);
  await click("Open preview");
  await expect(page.getByText("Private preview · checkout")).toBeVisible();
  if (process.argv.includes("--migrations")) {
    await click("Migrations");
    await click("Browse PR files");
    await expect(page.getByText(/No imported files/)).toBeVisible();
    if (process.argv.includes("--mock-import")) {
      await page.route("**/api/free/previews/imports", (route) =>
        route.fulfill({
          json: {
            imports: [
              {
                repository: "studio/web",
                name: "pr-31",
                head: "a".repeat(40),
                files: [
                  { path: "db/web.sql", sql: "UPDATE cloud_test SET id=id+1;" },
                ],
              },
            ],
          },
        }),
      );
      await click("Refresh PR files");
      await click("Add files from #31");
      await expect(
        page.getByRole("link", { name: /studio.web #31/ }),
      ).toHaveAttribute(
        "href",
        "https://github.com/studio/web/blob/" + "a".repeat(40) + "/db/web.sql",
      );
      await click("Test files");
      await expect(page.getByText(/An import changed/)).toBeVisible();
      await click("Remove file 1");
    }
    await page.getByLabel("Add SQL files").setInputFiles([
      {
        name: "api.sql",
        mimeType: "text/plain",
        buffer: Buffer.from("UPDATE cloud_test SET id=id+1;"),
      },
      {
        name: "web.sql",
        mimeType: "text/plain",
        buffer: Buffer.from("UPDATE cloud_test SET id=98;"),
      },
    ]);
    await click("Test files");
    await expect(page.getByText(/Test passed/)).toBeVisible({ timeout: 20000 });
    expect((await list())[0].revision).toBe(1);
    const staged = await (await api.get("/api/free/usage", { headers })).json();
    expect(staged.storage.staged_bytes).toBeGreaterThan(0);
    expect(staged.storage.active_previews).toBe(1);
    await click("Move file 2 up");
    await expect(page.getByText(/Test passed/)).toHaveCount(0);
    await click("Test files");
    await click("Save tested result");
    await expect(page.getByText(/Saved tested migrations/)).toBeVisible();
  } else {
    await page.locator(".cm-content").click();
    await page.keyboard.press("ControlOrMeta+a");
    await page.keyboard.insertText(
      "UPDATE cloud_test SET id=99; SELECT id FROM cloud_test",
    );
    await click("Run & save");
    await expect(page.locator("td").first()).toHaveText("99");
  }
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= innerWidth,
    ),
  ).toBe(true);
  const data = {
    branch: "main",
    sql: "SELECT id FROM cloud_test",
    save: false,
  };
  const query = async (endpoint, opts) =>
    api.post("/api/free/" + endpoint + "/query", { headers, ...opts });
  expect(
    (await query("previews", { data: { ...data, preview: id } })).status(),
  ).toBe(409);
  expect(
    (await query("workspace", { data: { ...data, preview: id } })).status(),
  ).toBe(400);
  expect(
    (await (await query("workspace", { data })).json()).results[0].rows,
  ).toEqual([["41"]]);
  expect((await list())[0].revision).toBe(2);
  await click("Projects");
  const download = page.waitForEvent("download");
  await click("Download");
  const bytes = readFileSync(await (await download).path());
  if (process.argv.includes("--migrations")) {
    await page.getByText(/Migration receipt · main · r2/).click();
    const file = page.waitForEvent("download");
    await click("Export receipt");
    const raw = readFileSync(await (await file).path(), "utf8");
    expect(raw).not.toContain("UPDATE");
    expect(raw).not.toContain("api.sql");
    const receipt = JSON.parse(raw);
    expect(receipt.imageSha256).toBe(
      createHash("sha256").update(bytes).digest("hex"),
    );
    expect(receipt.files.map((f) => f.sha256)).toEqual(
      ["UPDATE cloud_test SET id=98;", "UPDATE cloud_test SET id=id+1;"].map(
        (sql) => createHash("sha256").update(sql).digest("hex"),
      ),
    );
    const verify = page.getByLabel("Check a downloaded");
    const wrong = Buffer.from(bytes);
    wrong[0] ^= 1;
    for (const buffer of [wrong, bytes]) {
      await verify.setInputFiles({
        name: "checkout.pga",
        mimeType: "application/octet-stream",
        buffer,
      });
      await expect(
        page.getByText(
          buffer === bytes
            ? "File matches this revision."
            : "File differs from this revision.",
        ),
      ).toBeVisible();
    }
    console.log(
      "Receipt download, ordered hashes and local database verification passed",
    );
  }
  const reader = await import("../../demo/web/pkg/pgarbor_wasm.js?download");
  await reader.default({
    module_or_path: readFileSync(
      new URL("../../demo/web/pkg/pgarbor_wasm_bg.wasm", import.meta.url),
    ),
  });
  reader.open_image(bytes);
  expect(JSON.parse(reader.exec(data.sql)).results[0].rows).toEqual([["99"]]);
  if (process.argv.includes("--migrations")) {
    const endpoint = "/api/free/usage";
    expect((await other.api.get(endpoint, { headers })).status()).toBe(409);
    const data = await (await api.get(endpoint, { headers })).json();
    expect(data.storage.preview_bytes).toBe(bytes.length);
    expect(data.storage.staged_bytes).toBe(0);
    expect(data.used).toBe(4);
    expect(data.recorded_today).toBe(4);
    expect(
      Object.fromEntries(data.requests.map((row) => [row.scope, row.requests])),
    ).toEqual({ preview: 1, migration: 2, project: 1 });
    expect(JSON.stringify(data)).not.toMatch(
      /checkout|Orchard|cloud_test|SELECT|UPDATE/,
    );
    if (process.argv.includes("--cpu")) {
      await expect
        .poll(
          async () => {
            const usage = await (await api.get(endpoint, { headers })).json();
            return usage.requests.reduce((n, r) => n + r.timed, 0);
          },
          { timeout: 25000, intervals: [1500, 3000, 5000] },
        )
        .toBe(4);
    }
    await page.keyboard.press("Escape");
    await click("Usage");
    const dialog = page.getByRole("dialog");
    await expect(dialog.getByText("Migration tests")).toBeVisible();
    await click("31 days");
    await expect(
      dialog.getByRole("button", { name: /^20.*(requests|No data)$/ }),
    ).toHaveCount(31);
    expect(
      await dialog.evaluate((d) => d.scrollWidth <= d.clientWidth + 1),
    ).toBe(true);
    const saved = page.waitForEvent("download");
    await click("Export 31 days");
    const csv = readFileSync(await (await saved).path(), "utf8")
      .trim()
      .split("\r\n");
    expect(csv).toHaveLength(32);
    await expect(
      dialog.getByText("Response data", { exact: true }),
    ).toBeVisible();
    const [fullDay, sqlBytes, fileBytes, backupBytes, monitorBytes, apiBytes] =
      csv.at(-1).split(",").slice(16);
    expect(fullDay).toBe("0");
    expect(Number(sqlBytes)).toBeGreaterThan(0);
    expect(Number(fileBytes)).toBeGreaterThanOrEqual(bytes.length);
    expect([backupBytes, monitorBytes]).toEqual(["0", "0"]);
    expect(Number(apiBytes)).toBeGreaterThan(0);
    if (process.argv.includes("--cpu")) {
      await expect(dialog.getByText("4 of 4 timed")).toBeVisible();
      expect(
        csv[0].endsWith(
          ",timed_requests,sql_cpu_ms,sql_wall_ms,report_id,transfer_full_day,sql_response_bytes,file_response_bytes,backup_response_bytes,monitor_response_bytes,api_response_bytes",
        ),
      ).toBe(true);
      const [timed, cpu, wall, reportId] = csv.at(-1).split(",").slice(12, 16);
      expect(reportId).toMatch(/^meter_[a-f0-9]{32}$/);
      expect(timed).toBe("4");
      expect(cpu).toMatch(/^\d+$/);
      expect(wall).toMatch(/^\d+$/);
      console.log("Cloud SQL timing receipts", { timed, cpu, wall });
    }
    expect(csv[1].split(",")[1]).toBe("");
    expect(csv.at(-1).split(",").slice(0, 6)).toEqual([
      data.today,
      "4",
      "1",
      "1",
      "2",
      "0",
    ]);
    await page.keyboard.press("Escape");
    await click("Database previews");
    console.log(
      "Account usage, staged storage, quota reconciliation, isolation and 31-day mobile CSV passed",
    );
  }
  await click("Delete checkout");
  await click("Cancel");
  await expect(open).toBeVisible();
  await click("Delete checkout");
  await click("Delete preview");
  await expect(open).toHaveCount(0);
  expect((await list()).length).toBe(0);
  expect(
    (
      await api.get(url, { headers: { ...headers, "x-revision": "2" } })
    ).status(),
  ).toBe(404);
  console.log(
    "Mobile Cloud SQL preview, account isolation, private link, stale saves, portable download, source preservation and deletion passed",
  );
} finally {
  try {
    await cleanup(clients, origin, password);
  } finally {
    await browser.close();
  }
}
