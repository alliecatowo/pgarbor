// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import {
  Encrypter,
  generateIdentity,
  identityToRecipient,
} from "age-encryption";
import init, {
  exec,
  fork_branch,
  switch_branch,
  save_image,
} from "../../demo/web/pkg/pgarbor_wasm.js";

await init({
  module_or_path: readFileSync(
    new URL("../../demo/web/pkg/pgarbor_wasm_bg.wasm", import.meta.url),
  ),
});
expect(
  JSON.parse(
    exec(
      "CREATE TABLE recovery_test(id int); INSERT INTO recovery_test VALUES (41)",
    ),
  ).ok,
).toBe(true);
expect(JSON.parse(fork_branch("review", "main")).ok).toBe(true);
expect(JSON.parse(switch_branch("review")).ok).toBe(true);
expect(JSON.parse(exec("UPDATE recovery_test SET id=42")).ok).toBe(true);
const image = Buffer.from(save_image());
const key = await generateIdentity();
const writer = new Encrypter();
writer.addRecipient(await identityToRecipient(key));
const encrypted = Buffer.from(await writer.encrypt(image));
const url = new URL(
  "/console/recovery",
  process.argv[2] || "http://127.0.0.1:8149",
);
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
try {
  for (const width of [320, 1360]) {
    const page = await browser.newPage({ viewport: { width, height: 840 } });
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    page.setDefaultTimeout(12000);
    await page.goto(url.href);
    const file = (name, buffer) => ({
      name,
      mimeType: "application/octet-stream",
      buffer,
    });
    const input = page.getByLabel("Check backup locally");
    await expect(input).toBeVisible();
    let unexpected = 0,
      downloads = 0;
    page.context().on("request", (r) => {
      const u = new URL(r.url());
      if (u.pathname.endsWith(".wasm")) downloads++;
      if (
        r.method() !== "GET" ||
        u.origin !== url.origin ||
        !(
          u.pathname.startsWith("/_next/static/") ||
          u.pathname.startsWith("/runtime/") ||
          u.pathname === "/icon.svg"
        ) ||
        decodeURIComponent(u.href).includes("recovery_test") ||
        u.href.includes(key)
      )
        unexpected++;
    });
    await input.setInputFiles(file("project.pga.age", encrypted));
    const identity = page.getByLabel(/Recovery key for/);
    await identity.setInputFiles(
      file("wrong.key", Buffer.from(await generateIdentity())),
    );
    await expect(page.getByText(/Cannot unlock backup/)).toBeVisible();
    await identity.setInputFiles(file("recovery.key", Buffer.from(key)));
    await expect(page.getByText("Opened locally")).toBeVisible();
    await expect(page.getByText("Upload and restore")).toHaveCount(0);
    const hash = (bytes) => createHash("sha256").update(bytes).digest("hex");
    await expect(
      page.getByText("Database SHA-256 " + hash(image)),
    ).toBeVisible();
    await page.getByText("Encrypted file SHA-256").click();
    await expect(page.getByText(hash(encrypted))).toBeVisible();
    await page.getByText("Query backup locally").click();
    const run = page.getByRole("button", { name: "Run locally" });
    const editor = page.getByLabel("Backup SQL");
    const cell = page.locator("td");
    await run.click();
    await expect(cell).toHaveText("41");
    await page.getByLabel("Backup branch").selectOption("review");
    await expect(cell).toHaveCount(0);
    await run.click();
    await expect(cell).toHaveText("42");
    await editor.fill("UPDATE recovery_test SET id=97 RETURNING id;");
    await editor.press("Control+Enter");
    await expect(cell).toHaveText("97");
    await editor.fill("SELECT id FROM missing_table;");
    await run.click();
    await expect(
      page.getByRole("alert").filter({ hasText: "missing_table" }),
    ).toBeVisible();
    await expect(cell).toHaveCount(0);
    await editor.fill("SELECT id FROM recovery_test;");
    await run.click();
    await expect(cell).toHaveText("42");
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    await page.getByText("Export decrypted database").click();
    const pending = page.waitForEvent("download");
    await page.getByText("Download unencrypted copy").click();
    expect(readFileSync(await (await pending).path()).equals(image)).toBe(true);
    await page.getByText("Clear backup and results").click();
    await expect(cell).toHaveCount(0);
    await expect(page.getByText("Opened locally")).toHaveCount(0);
    await input.setInputFiles(file("backup.pga", image));
    await expect(page.getByText("Opened locally")).toBeVisible();
    await expect(page.getByText("Export decrypted database")).toHaveCount(0);
    expect(errors).toEqual([]);
    expect(unexpected).toBe(0);
    expect(downloads, "one engine load for both files and all queries").toBe(1);
    await page.close();
    console.log(
      width,
      "local recovery, wrong key, branch SQL, discarded writes, export and network isolation passed",
    );
  }
} finally {
  await browser.close();
}
