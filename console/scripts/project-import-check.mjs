// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { randomBytes } from "node:crypto";
import { cleanup } from "./cloud-test-cleanup.mjs";
const baseURL = process.argv[2] || "http://localhost:8149";
if (!["http://localhost:8149", "https://pgarbor.vercel.app"].includes(baseURL))
  throw Error("Unexpected host");
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
const ctx = await browser.newContext({
  baseURL,
  viewport: { width: 320, height: 844 },
});
const password = randomBytes(18).toString("hex");
const username = "lab" + randomBytes(7).toString("hex");
let created = false;
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

function fixture(value) {
  const dir = mkdtempSync(join(tmpdir(), "pgarbor-import-"));
  try {
    const source = join(dir, "shop.sqlite"),
      output = join(dir, "shop.pga");
    execFileSync("python3", [
      "-I",
      "-c",
      `import sqlite3,sys
db=sqlite3.connect(sys.argv[1])
db.executescript("CREATE TABLE orders(id integer primary key,units int,private_note text); INSERT INTO orders VALUES (1,${value},'omit-this-field');")
db.close()`,
      source,
    ]);
    execFileSync(
      "python3",
      [
        "-I",
        fileURLToPath(new URL("./import_snapshot.py", import.meta.url)),
        "sqlite",
        source,
        "orders",
        "--columns",
        "orders=id,units",
        "--output",
        output,
      ],
      {
        env: {
          ...process.env,
          PGARBOR_BIN: fileURLToPath(
            new URL("../../target/debug/pgarbor", import.meta.url),
          ),
        },
      },
    );
    const image = readFileSync(output);
    expect(image.includes("omit-this-field")).toBe(false);
    expect(image.includes("private_note")).toBe(false);
    return image;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
try {
  const main = fixture(41),
    preview = fixture(42);
  const signup = await ctx.request.post("/api/free/sign-up/email", {
    headers: { origin: baseURL },
    data: { username, password },
  });
  expect(signup.status()).toBeLessThan(300);
  created = true;
  const page = await ctx.newPage();
  page.setDefaultTimeout(20000);
  const uploads = [];
  page.on("request", (r) => {
    if (r.method() === "PUT") uploads.push(new URL(r.url()).pathname);
  });
  const click = (name) => page.getByText(name, { exact: true }).first().click();
  const file = (buffer) =>
    page.getByLabel("Local database file").setInputFiles({
      name: "shop.pga",
      mimeType: "application/octet-stream",
      buffer,
    });
  const query = "SELECT SUM(units) FROM orders";
  await page.goto("/console");
  await click("Import a database");
  await file(Buffer.from("invalid"));
  await expect(page.locator("main [role=alert]")).toContainText(
    "Could not open every branch",
  );
  await file(Buffer.alloc(1048577));
  await expect(page.locator("main [role=alert]")).toContainText("1 MiB");
  await file(main);
  await click("Test SQL locally");
  await page.getByLabel("Import SQL").fill(query);
  await click("Run locally");
  await expect(page.locator("td").first()).toHaveText("41");
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    320,
  );
  expect(uploads).toEqual([]);
  await click("Upload new project");
  await expect(
    page.getByText("Imported and verified against your file."),
  ).toBeVisible({ timeout: 30000 });
  await page.setViewportSize({ width: 1360, height: 900 });
  await click("Import a database");
  await file(preview);
  await expect(
    page.getByText("Upload to preview", { exact: true }),
  ).toBeVisible();
  expect(uploads).toEqual(["/api/free/workspace"]);
  await click("Upload to preview");
  await expect(
    page.getByText("Preview verified against your file."),
  ).toBeVisible({ timeout: 30000 });
  await click("Open imported preview");
  async function check(expected) {
    await page.getByLabel("SQL query").fill(query);
    await page.getByRole("button", { name: "Run", exact: true }).click();
    await expect(page.locator("td").first()).toHaveText(expected);
  }
  await check("42");
  await click("Projects");
  await expect(page.getByRole("dialog")).toBeVisible();
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Cloud SQL", exact: true }).click();
  await check("41");
  expect(uploads).toEqual(["/api/free/workspace", "/api/free/previews/backup"]);
  console.log(
    "SQLite to native file, mobile local query, verified project and isolated Cloud SQL preview passed",
  );
} finally {
  try {
    if (created) await cleanup([ctx], { origin: baseURL }, password);
  } finally {
    await browser.close();
  }
}
