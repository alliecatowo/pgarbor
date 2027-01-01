// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { cleanup } from "./cloud-test-cleanup.mjs";
import { chromium, expect } from "@playwright/test";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import init, {
  exec,
  fork_branch,
  create_snapshot,
  switch_branch,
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
expect(JSON.parse(create_snapshot("main", "original")).ok).toBe(true);
expect(JSON.parse(switch_branch("review")).ok).toBe(true);
expect(JSON.parse(exec("UPDATE cloud_test SET id=42")).ok).toBe(true);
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
      viewport: { width: 320, height: 844 },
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
  const page = await ctx.newPage();
  page.setDefaultTimeout(15000);
  page.on("dialog", (d) => d.accept());
  if (process.argv[3] === "--history") {
    const { checkHistory } = await import("./history-check.mjs");
    await checkHistory({ page, api, headers });
  } else if (process.argv[3] === "--sdk") {
    if (baseURL !== "https://pgarbor.vercel.app")
      throw Error("Only disposable hosted accounts support this drill");
    const { spawnSync } = await import("node:child_process");
    const issued = await api.post("/api/free/sql/access", {
      headers,
      data: { password, access: { branch: "review", writable: true } },
    });
    expect(issued.status()).toBe(200);
    const { token, id } = await issued.json();
    const verifier = await api.post("/api/free/sql/access", {
      headers,
      data: { password, access: { branch: "main", writable: false } },
    });
    expect(verifier.status()).toBe(200);
    const checkToken = (await verifier.json()).token;
    const { sdkSource } = await import("../lib/sdk-source.ts");
    const bound = sdkSource(
      "node",
      "review",
      "SELECT id FROM cloud_test",
      undefined,
      {
        id,
        target: "project",
        branch: "review",
        writable: true,
        vercel: false,
      },
    );
    for (const credential of [checkToken, token]) {
      const result = spawnSync("node", ["--input-type=module"], {
        input: bound,
        cwd: process.argv[4],
        env: { PATH: process.env.PATH, PGARBOR_SQL_TOKEN: credential },
        timeout: 90000,
        encoding: "utf8",
      });
      if (credential === checkToken) {
        expect(result.status).toBe(1);
        expect(
          result.stderr.includes("Error: Unexpected PGArbor connection"),
        ).toBe(true);
      } else {
        expect(result.status).toBe(0);
        expect(result.stdout.trim().split(" ")[0]).toBe(headers["x-revision"]);
      }
    }
    for (const [cmd, ...args] of [
      ["node", "generated.mjs"],
      [".venv/bin/python", "generated.py"],
      ["./generated-go"],
      ["./generated-rust"],
    ]) {
      const result = spawnSync(cmd, args, {
        cwd: process.argv[4],
        env: {
          PATH: process.env.PATH,
          PGARBOR_SQL_TOKEN: token,
          PGARBOR_GRANT_ID: id,
        },
        timeout: 90000,
        encoding: "utf8",
      });
      expect(result.status, cmd + " generated example").toBe(0);
      expect(result.stdout.trim().split(/\s+/)[0]).toBe(headers["x-revision"]);
    }
    console.log(
      "Generated Node, Python, Go and Rust examples queried a live branch with bound text and NULL",
    );
    for (const [cmd, ...args] of [
      ["node", "app.mjs"],
      [".venv/bin/python", "app.py"],
      ["./app-go"],
      ["./app-rust"],
    ]) {
      const result = spawnSync(cmd, args, {
        cwd: process.argv[4],
        env: {
          PATH: process.env.PATH,
          PGARBOR_SQL_TOKEN: token,
          PGARBOR_GRANT_ID: id,
        },
        timeout: 90000,
      });
      expect(result.status, cmd + " query/save/conflict").toBe(0);
      console.log(
        cmd,
        "grant, pinned read, bound NULL, save and stale read/write rejection passed",
      );
    }
    for (const [branch, id] of [
      ["main", "41"],
      ["review", "46"],
    ]) {
      const res = await fetch(baseURL + "/api/free/sql", {
        method: "POST",
        headers: {
          authorization: "Bearer " + (branch === "main" ? checkToken : token),
          "content-type": "application/json",
        },
        body: JSON.stringify({ branch, sql: "SELECT id FROM cloud_test" }),
        redirect: "error",
      });
      expect(res.status).toBe(200);
      expect((await res.json()).results[0].rows).toEqual([[id]]);
    }
    console.log("Four SDK writes preserved main and advanced review by four");
  } else if (process.argv.includes("--app")) {
    await page.goto("/console");
    const { checkApp } = await import("./cloud-app-check.mjs");
    await checkApp({ page, api, headers, password, baseURL });
  } else {
    const workspace = "/api/free/workspace";
    let uploads = 0;
    page.on("request", (r) => {
      if (r.method() === "PUT" && r.url().endsWith(workspace)) uploads++;
    });
    await page.goto("/console");
    const click = (text) => page.getByText(text, { exact: true }).click();
    await click("Back up & verify");
    const downloadFile = async (label) => {
      const pending = page.waitForEvent("download");
      await click(label);
      return (await pending).path();
    };
    let sentKey = false;
    page.on("request", (req) => {
      if (
        req.url().includes("AGE-SECRET-KEY-") ||
        req.postDataBuffer()?.includes("AGE-SECRET-KEY-")
      )
        sentKey = true;
    });
    const wrongKey = await downloadFile("Download new recovery key");
    const key = await downloadFile("Download new recovery key");
    let encrypted = readFileSync(
      await downloadFile("Download encrypted backup"),
    );
    await click("Unencrypted export");
    const pending = page.waitForEvent("download");
    await click("Download cloud backup");
    const download = await pending;
    const data = readFileSync(await download.path());
    const input = page.getByLabel("Check backup locally");
    const unlock = async (buffer, identity) => {
      await input.setInputFiles({
        name: "backup.pga.age",
        mimeType: "application/octet-stream",
        buffer,
      });
      await page.getByLabel(/Recovery key for/).setInputFiles(identity);
    };
    expect(encrypted.equals(data)).toBe(false);
    const { spawnSync } = await import("node:child_process");
    const recovered = spawnSync("age", ["-d", "-i", key], {
      input: encrypted,
      maxBuffer: 2 * 1048576,
    });
    expect(recovered.status, "age CLI decrypt").toBe(0);
    expect(recovered.stdout.equals(data)).toBe(true);
    await unlock(encrypted, wrongKey);
    await expect(page.getByText(/Cannot unlock backup/)).toBeVisible();
    await unlock(encrypted.subarray(0, -1), key);
    await expect(page.getByText(/Cannot unlock backup/)).toBeVisible();
    await unlock(encrypted, key);
    await expect(page.getByText("Matches this cloud save")).toBeVisible();
    console.log(
      "Encrypted backup, age CLI interoperability, wrong key and truncation passed",
    );
    const check = (buffer) =>
      input.setInputFiles({
        name: "backup.pga",
        mimeType: "application/octet-stream",
        buffer,
      });
    await check(data);
    await expect(page.getByText("Matches this cloud save")).toBeVisible();
    await expect(page.getByText(/1 public table · 1 snapshot$/)).toBeVisible();
    await expect(
      page.locator("li").getByText("review", { exact: true }),
    ).toBeVisible();
    await click("Daily backups with GitHub");
    await page
      .getByLabel("Backup repository", { exact: true })
      .fill("alliecatowo/pgarbor");
    await page.getByLabel("Backup repository ID").fill("1421069850");
    await page.getByLabel("Backup owner ID").fill("98134425");
    await page.getByLabel("Confirm backup password").fill(password);
    await click("Authorize encrypted backups");
    await expect(page.getByText("No backup sent yet.")).toBeVisible();
    const status = async () =>
      (await (await api.get("/api/free/backups", { headers })).json()).backup;
    await click("Check backups on your machine");
    await expect(page.getByText(/mise run verify-github-backup --/)).toHaveText(
      "mise run verify-github-backup -- alliecatowo/pgarbor " +
        (await status()).id +
        " KEY_FILE",
    );
    const { checkPatch } = await import("./repository-setup-check.mjs");
    await click("Install workflows");
    await checkPatch(page, page, ["backup"]);
    const active = await status();
    expect(
      active.recipient ===
        (await page.getByLabel("Public age recipient").inputValue()),
    ).toBe(true);
    if (process.argv.includes("--archive")) {
      if (baseURL !== "https://pgarbor.vercel.app")
        throw Error("Use the production origin for a GitHub delivery drill");
      const { checkArchive } = await import("./archive-delivery.mjs");
      const archive = await checkArchive(active.id, key, data, status);
      encrypted = archive.bytes;
      const latest = await status();
      const issued = await api.post("/api/free/metrics/access", {
        headers,
        data: { password },
      });
      expect(issued.status()).toBe(200);
      const { token } = await issued.json();
      const report = await fetch(baseURL + "/api/free/metrics", {
        headers: { authorization: "Bearer " + token },
        redirect: "error",
      });
      expect(report.status).toBe(200);
      const metrics = await report.text();
      for (const [k, v] of Object.entries({
        configured: 1,
        stalled: 0,
        overdue: 0,
        confirmed_seconds: latest.confirmed,
        expiry_seconds: latest.expires,
      }))
        expect(
          metrics.includes("pgarbor_cloud_backup_" + k + " " + v + "\n"),
        ).toBe(true);
      for (const value of [
        latest.artifact,
        latest.repository,
        latest.confirmed_digest,
        latest.recipient,
      ])
        expect(metrics.includes(value)).toBe(false);
      await expect
        .poll(
          async () => {
            const { transfers } = await (
              await api.get("/api/free/usage", { headers })
            ).json();
            return ["backup", "monitor"].map((scope) =>
              transfers
                .filter((t) => t.scope === scope)
                .reduce((sum, t) => sum + t.bytes, 0),
            );
          },
          { timeout: 15000, intervals: [1000, 2000, 3000] },
        )
        .toEqual([encrypted.length, Buffer.byteLength(metrics)]);
      console.log(
        "Confirmed backup timing, metrics privacy and exact encrypted and monitoring response bytes passed",
      );
      await click("Refresh backup status");
      await expect(page.getByText(/Upload confirmed/)).toBeVisible({
        timeout: 15000,
      });
      await expect(
        page.getByText(/mise run verify-github-backup .* --run/),
      ).toContainText(
        "--run " +
          latest.confirmed_run +
          " --revision " +
          latest.confirmed_revision +
          " --sha256 " +
          latest.confirmed_digest,
      );
      await click("Verify this download offline");
      await expect(page.getByText(/mise run verify-backup --/)).toContainText(
        "--revision " +
          latest.confirmed_revision +
          " --sha256 " +
          latest.confirmed_digest,
      );
      const pair = (revision) =>
        input.setInputFiles([
          {
            name: "project.pga.age",
            mimeType: "application/octet-stream",
            buffer: encrypted,
          },
          {
            name: "manifest.json",
            mimeType: "application/json",
            buffer: Buffer.from(
              JSON.stringify({ ...archive.manifest, revision }),
            ),
          },
        ]);
      await pair(String(Number(archive.manifest.revision) + 1));
      await expect(page.getByText(/manifest revision conflicts/)).toBeVisible();
      await pair(archive.manifest.revision);
      await expect(
        page.getByText(/Matches confirmed GitHub upload/),
      ).toBeVisible();
      await page.getByLabel(/Recovery key for/).setInputFiles(key);
      await expect(page.getByText("Matches this cloud save")).toBeVisible();
      console.log(
        "GitHub artifact, manifest and confirmed revision matched in the console",
      );
    }
    await click("Revoke backup access");
    await expect(page.getByLabel("Backup repository ID")).toBeVisible();
    expect(await status()).toBeNull();
    await expect(page.getByText(/Matches confirmed GitHub upload/)).toHaveCount(
      0,
    );
    console.log("Backup-only authorization and revocation passed");
    await click("Delete cloud copy");
    const start = Date.now();
    await click("Restore from backup");
    await check(Buffer.from("invalid"));
    await expect(page.getByText(/Could not open every branch/)).toBeVisible();
    await check(Buffer.alloc(1048577));
    await expect(page.getByText(/Choose a nonempty/)).toBeVisible();
    await unlock(encrypted, key);
    await expect(page.getByText("Ready to restore")).toBeVisible();
    await click("Query backup locally");
    await page.getByLabel("Backup branch").selectOption("review");
    await click("Run locally");
    await expect(
      page.locator("details[open] td").filter({ hasText: /^42$/ }),
    ).toBeVisible();
    await page
      .getByLabel("Backup SQL")
      .fill("DELETE FROM cloud_test RETURNING id;");
    await click("Run locally");
    await expect(page.getByText(/review · DELETE 1/)).toBeVisible();
    await click("Query backup locally");
    expect(uploads).toBe(0);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBeLessThanOrEqual(320);
    const raced = await api.put(workspace, {
      headers: { ...headers, "x-revision": "0", "x-project-name": "Other tab" },
      data,
    });
    expect(raced.status()).toBe(204);
    await click("Upload and restore");
    await expect(page.getByText(/Project or session changed/)).toBeVisible();
    expect((await (await api.get("/api/free/me")).json()).project.name).toBe(
      "Other tab",
    );
    expect(
      (
        await api.delete(workspace, {
          headers: { ...headers, "x-revision": raced.headers()["x-revision"] },
        })
      ).status(),
    ).toBe(204);
    await click("Upload and restore");
    await expect(
      page.getByText("Restored and verified against your backup."),
    ).toBeVisible();
    const { project } = await (await api.get("/api/free/me")).json();
    expect(project.name).toBe("Recovered");
    expect(project.revision).not.toBe(Number(headers["x-revision"]));
    for (const [branch, value] of [
      ["main", "41"],
      ["review", "42"],
    ]) {
      const result = await api.post(workspace + "/query", {
        headers: { ...headers, "x-revision": String(project.revision) },
        data: { branch, sql: "SELECT id FROM cloud_test", save: false },
      });
      expect((await result.json()).results[0].rows).toEqual([[value]]);
    }
    expect(sentKey).toBe(false);
    console.log(
      "Verified mobile download, invalid files, concurrent create, deletion and branch data recovery in",
      Date.now() - start,
      "ms",
    );
    const openBranch = async (editor) => {
      const queries = [];
      const watch = (req) => {
        if (req.url().endsWith(workspace + "/query")) queries.push(req);
      };
      page.on("request", watch);
      await page
        .getByRole("button", { name: "Project branch, current branch main" })
        .click();
      await page.getByRole("menuitem", { name: /^review/ }).click();
      await expect(
        page.getByRole("button", {
          name: "Project branch, current branch review",
        }),
      ).toBeVisible();
      expect(queries.length).toBe(0);
      page.off("request", watch);
      await page.getByRole("button", { name: editor, exact: true }).click();
    };
    await openBranch("Cloud SQL");
    await expect(page.getByLabel("Cloud branch")).toHaveValue("review");
    await page.getByLabel("SQL query").fill("SELECT id FROM cloud_test;");
    await page.getByRole("button", { name: "Run", exact: true }).click();
    await expect(page.locator("td").first()).toHaveText("42");
    await click("Projects");
    await page.setViewportSize({ width: 1280, height: 850 });
    await expect(
      page.getByLabel("Account overview", { exact: true }),
    ).toContainText("of 120 left");
    await openBranch("Open database");
    await expect(
      page.getByRole("button", {
        name: "Switch branch, current branch review",
      }),
    ).toBeEnabled();
    await page.getByLabel("SQL query").fill("SELECT id FROM cloud_test;");
    await page.getByLabel("SQL query").press("Control+Enter");
    await expect(page.locator("td").first()).toHaveText("42");
    console.log(
      "Project picker opened the restored review branch in both editors without a SQL request for listing",
    );
  }
} finally {
  try {
    await cleanup(clients, origin, password);
  } finally {
    await browser.close();
  }
}
