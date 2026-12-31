// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { execFileSync } from "node:child_process";
import { mkdtemp, rm, readFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const bin =
  process.env.PGARBOR_BIN ||
  fileURLToPath(new URL("../../target/debug/pgarbor", import.meta.url));
const cli = (...args) =>
  JSON.parse(execFileSync(bin, ["--json", ...args], { encoding: "utf8" }));
const dir = await mkdtemp(join(tmpdir(), "pgarbor-browser-"));
let browser;
try {
  const source = join(dir, "portable.pga");
  cli("init", source);
  cli(
    "exec",
    source,
    "-c",
    "CREATE TABLE tickets(id int); INSERT INTO tickets VALUES(42);",
  );
  const original = await readFile(source);
  browser = await chromium.launch({
    channel: process.env.CHROME_CHANNEL || "chrome",
  });
  for (const width of [1370, 320]) {
    const page = await browser.newPage({ viewport: { width, height: 940 } });
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    const button = (name) => page.getByRole("button", { name });
    const click = (name) => button(name).click();
    await page.goto(process.argv[2] || "http://127.0.0.1:3000");
    await expect(page.getByText("Velvet Circuit").first()).toBeVisible({
      timeout: 60000,
    });
    if (width === 1370) {
      await click("New branch");
      await page.getByLabel("Branch name").fill("ticket-price");
      await click("Create branch");
      await click("Examples");
      await page.getByText("Raise one ticket price").click();
      await click("Run SQL");
      await expect(page.locator("td").last()).toHaveText("25");
      await click("Files");
      const download = page.waitForEvent("download");
      await click("Save .pga copy");
      const festival = join(dir, "festival.pga");
      await (await download).saveAs(festival);
      cli("verify", festival);
      for (const [branch, price] of [
        ["main", 20],
        ["ticket-price", 25],
      ]) {
        expect(
          cli(
            "exec",
            festival,
            "-b",
            branch,
            "-c",
            "SELECT price FROM shows WHERE id = 1",
          ).statements[0].rows,
        ).toEqual([[price]]);
      }
      await page.reload();
      await expect(page.getByText("Velvet Circuit").first()).toBeVisible({
        timeout: 60000,
      });
    }
    const choose = async (file) => {
      await page.locator('input[type="file"]').setInputFiles(file);
    };
    const confirm = async () => {
      await expect(button("Replace workspace")).toBeEnabled({ timeout: 35000 });
      await click("Replace workspace");
    };
    await click("Files");
    await choose({
      name: "broken.pga",
      mimeType: "application/octet-stream",
      buffer: Buffer.from([1, 2, 3]),
    });
    await expect(page.getByText(/Your workspace is unchanged/)).toBeVisible({
      timeout: 35000,
    });
    await page.keyboard.press("Escape");
    await expect(page.getByText("Velvet Circuit").first()).toBeVisible();
    await click("Files");
    await page.route(
      "**/runtime/engine.js",
      (route) =>
        route.fulfill({
          contentType: "application/javascript",
          body: "self.onmessage=()=>{}",
        }),
      { times: 1 },
    );
    const stalled = page.waitForResponse("**/runtime/engine.js");
    await choose(source);
    await stalled;
    await click("Cancel check");
    await expect(button("Replace workspace")).toHaveCount(0);
    await click("Retry check");
    const dialog = page.getByRole("dialog");
    await expect(dialog.getByText(/Public tables .*tickets/)).toBeVisible({
      timeout: 35000,
    });
    expect(
      await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await page.keyboard.press("Escape");
    await expect(page.getByText("Velvet Circuit").first()).toBeVisible();
    await click("Files");
    await choose(source);
    await confirm();
    await expect(
      page.getByRole("heading", { name: "portable.pga" }),
    ).toBeVisible({ timeout: 20000 });
    const query = async (sql) => {
      await page.locator(".cm-content").click();
      await page.keyboard.press("ControlOrMeta+a");
      await page.keyboard.insertText(sql);
      await click("Run SQL");
      await expect(button("Run SQL")).toBeEnabled();
    };
    await query("BEGIN;");
    await expect(button("Files")).toBeDisabled();
    await query("ROLLBACK;");
    await click("New branch");
    await page.getByLabel("Branch name").fill("review");
    await click("Create branch");
    await expect(button("Files")).toBeEnabled();
    await query("UPDATE tickets SET id=91 RETURNING id;");
    await expect(page.locator("td").first()).toHaveText("91");
    await click("Files");
    const downloading = page.waitForEvent("download");
    await click("Save .pga copy");
    const copy = join(dir, "saved-" + width + ".pga");
    await (await downloading).saveAs(copy);
    cli("verify", copy);
    for (const [name, value] of [
      ["main", 42],
      ["review", 91],
    ]) {
      expect(
        cli("exec", copy, "-b", name, "-c", "SELECT id FROM tickets;")
          .statements[0].rows,
      ).toEqual([[value]]);
    }
    expect(Buffer.compare(original, await readFile(source))).toBe(0);
    await click("Files");
    await choose(source);
    await expect(button("Replace workspace")).toBeEnabled({ timeout: 35000 });
    await choose(copy);
    const picker = page.getByLabel("Open branch", { exact: true });
    await expect(picker).toHaveValue("main", { timeout: 35000 });
    if (width === 320) {
      await picker.selectOption("review");
      await expect(picker).toHaveValue("review", { timeout: 35000 });
    }
    await confirm();
    await expect(
      page.getByRole("heading", { name: "saved-" + width + ".pga" }),
    ).toBeVisible({ timeout: 20000 });
    if (width === 1370) {
      await click("Branches");
      await click(/^Switch to review$/);
    }
    await expect(
      page.getByRole("button", {
        name: "Switch branch, current branch review",
        exact: true,
      }),
    ).toBeVisible();
    await query("SELECT id FROM tickets;");
    await expect(page.locator("td").first()).toHaveText("91");
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    expect(errors).toEqual([]);
    await page.close();
    console.log(
      width,
      "native file → browser fork → CLI verification → browser reopen passed",
    );
  }
} finally {
  await browser?.close();
  await rm(dir, { recursive: true, force: true });
}
