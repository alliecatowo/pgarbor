// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { checkCsv } from "./import-csv.mjs";
import "./result-data-check.mjs";
import { readFile } from "node:fs/promises";
import { chromium, expect } from "@playwright/test";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
const url = new URL(process.argv[2] || "http://127.0.0.1:3000");
url.searchParams.set("playground", "festival");
try {
  for (const width of [1370, 320]) {
    const page = await browser.newPage({ viewport: { width, height: 940 } });
    page.setDefaultTimeout(12000);
    const button = (name) => page.getByRole("button", { name });
    const example = async (name) => {
      await button("Examples").click();
      await page.getByRole("menuitem", { name, exact: true }).click();
      await button("Run SQL").click();
    };
    let interrupted = false;
    if (width === 320) {
      await page.route(
        "**/pgarbor_wasm_bg.wasm",
        (route) => {
          interrupted = true;
          return route.abort("failed");
        },
        { times: 1 },
      );
    }
    await page.goto(url.href);
    const result = page.locator(".results");
    await expect(result).toContainText("72675", { timeout: 60000 });
    if (width === 320) expect(interrupted).toBe(true);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    await button("Branches").click();
    await button("New snapshot").click();
    await page.getByLabel("Snapshot name").fill("before-prices");
    await button("Save snapshot").click();
    const recover = button("Restore before-prices from preview");
    await expect(recover).toBeEnabled();
    const map = page.getByRole("region", { name: "Branch tree" });
    const filter = map.getByRole("searchbox");
    await filter.fill("BEFORE-PRICES");
    await expect(map.getByText("before-prices", { exact: true })).toBeVisible();
    await expect(map.getByText("main", { exact: true })).toBeVisible();
    await filter.fill("absent-snapshot");
    await map.getByRole("button", { name: "Clear search" }).click();
    await map.getByRole("button", { name: "Compare with main" }).click();
    await expect(page.locator("select[name=branch]")).toHaveValue("main");
    await page.keyboard.press("Escape");
    await button("New snapshot").click();
    await page.getByLabel("Snapshot name").fill("before-prices");
    await expect(button("Save snapshot")).toBeDisabled();
    await page.keyboard.press("Escape");
    await button("SQL editor").click();
    await expect(result).toContainText("72675");
    await example("Raise ticket prices");
    await expect(result.locator("tbody tr")).toHaveCount(2);
    await example("Sales by stage");
    await expect(result).toContainText("81550");
    await button("Compare").click();
    await page.locator("select[name=table]").selectOption("shows");
    await button("Compare rows").click();
    await expect(result.getByText("+ preview", { exact: true })).toHaveCount(2);
    await button("Examples").click();
    await page.getByRole("menuitem", { name: "Blank query" }).click();
    const editor = page.locator(".cm-content");
    await editor.click();
    const statement = "SELECT 287;";
    await page.keyboard.insertText("SELECT 1/0; " + statement);
    for (let i = 0; i < statement.length; i++)
      await page.keyboard.press("Shift+ArrowLeft");
    await page.keyboard.press("Control+Enter");
    await expect(result.locator("td").first()).toHaveText("287");
    await expect(editor).toContainText("SELECT 1/0;");
    const activity = page.getByRole("region", { name: "Query history" });
    await button("Run SQL").click();
    await expect(result.getByRole("alert")).toContainText("division by zero");
    await button("Activity").click();
    await activity.getByLabel("Activity type").selectOption("Failed");
    await activity.getByLabel("Search activity").fill("DIVISION BY ZERO");
    await activity.locator("summary").click();
    await expect(activity.locator("pre")).toHaveText(
      "SELECT 1/0; " + statement,
    );
    await button("Branches").click();
    await button("Switch to main").click();
    await expect(button("Switch branch, current branch main")).toBeEnabled();
    await editor.fill("SELECT 982 AS unsaved;");
    await button("Activity").click();
    await activity.getByLabel("Activity branch").selectOption("preview");
    await activity.getByLabel("Search activity").fill("287");
    await activity
      .locator("summary")
      .filter({ hasText: /^.*SQL.*287/ })
      .last()
      .click();
    await expect(activity.locator("details[open] pre")).toHaveText(statement);
    await expect(
      activity.locator("details[open]").getByText(/editor will stay on main/),
    ).toBeVisible();
    const downloadSQL = page.waitForEvent("download");
    await button("Download SQL").click();
    expect(await readFile(await (await downloadSQL).path(), "utf8")).toBe(
      statement,
    );
    await button("Open SQL").click();
    await expect(editor).toHaveText(statement);
    await expect(result).toContainText("Run SQL to see results on main");
    await button("Activity").click();
    await activity.getByLabel("Activity type").selectOption("Draft");
    await activity.locator("summary").click();
    await button("Open SQL").click();
    await expect(editor).toHaveText("SELECT 982 AS unsaved;");
    await button("Activity").click();
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    page.once("dialog", (d) => d.accept());
    await button("Clear history").click();
    await expect(activity.getByRole("status")).toContainText("new history");
    await button("SQL editor").click();
    await expect(editor).toHaveText("SELECT 982 AS unsaved;");
    await button("Branches").click();
    await button("Switch to preview").click();
    await expect(button("Switch branch, current branch preview")).toBeEnabled();
    console.log(
      width,
      "Selected SQL, errors, cross-branch load, export, draft recovery and clearing passed",
    );
    await editor.fill(
      "SELECT 10 AS sale, 'hide' AS secret, 'keep' AS tag UNION ALL SELECT 2, 'private', 'keep' UNION ALL SELECT 8, 'private', 'skip'",
    );
    await button("Run SQL").click();
    const sort = button("Sort loaded rows by sale");
    await sort.click();
    await expect(result.locator("td").first()).toHaveText("2");
    await page.getByLabel("Filter loaded rows").fill("keep");
    await button("Chart").click();
    await button("Export rows").click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("2 · secret").uncheck();
    await expect(dialog).toContainText("2 rows × 2 columns");
    expect(
      await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
    ).toBe(true);
    async function download(name) {
      const [file] = await Promise.all([
        page.waitForEvent("download"),
        button(name).click(),
      ]);
      const text = await readFile(await file.path(), "utf8");
      await file.delete();
      return text;
    }
    const exported = JSON.parse(await download("Download JSON"));
    expect(exported.rows).toEqual([
      ["2", "keep"],
      ["10", "keep"],
    ]);
    expect(exported.total).toBe(3);
    expect(exported.columns.map((c) => c.name)).toEqual(["sale", "tag"]);
    await dialog.getByLabel(/All loaded in original order/).check();
    expect(await download("Download CSV")).toBe(
      '"sale","tag"\r\n"10","keep"\r\n"2","keep"\r\n"8","skip"\r\n',
    );
    await page.keyboard.press("Escape");
    await editor.fill(
      "SELECT a.id FROM sales a CROSS JOIN sales b CROSS JOIN stages c",
    );
    await button("Run SQL").click();
    await expect(result).toContainText("100 of 300");
    await button("Export rows").click();
    await expect(dialog).toContainText("Partial result. Only 100 of 300");
    await button("Clear columns").click();
    await expect(button("Download CSV")).toBeDisabled();
    await page.keyboard.press("Escape");
    console.log(
      width,
      "sorted and filtered chart export, omitted columns and truncated results passed",
    );
    if (url.pathname.replace(/\/$/, "") === "/demo") {
      await button("Examples").click();
      await page.getByRole("menuitem", { name: "Blank query" }).click();
      await editor.click();
      const sql =
        "-- café 🌲\nUPDATE shows SET price = price + 1 WHERE id = 2 RETURNING price;";
      await page.keyboard.insertText(sql);
      await button("Share SQL").click();
      const link = await page.getByLabel("SQL link").inputValue();
      expect(link).toBe(
        url.origin + "/demo#sql=v1." + Buffer.from(sql).toString("base64url"),
      );
      await page.evaluate(() =>
        Object.defineProperty(navigator, "clipboard", {
          value: {
            writeText: async (value) => {
              window.copied = value;
            },
          },
        }),
      );
      await button("Copy link").click();
      await expect.poll(() => page.evaluate(() => window.copied)).toBe(link);

      const reader = await browser.newPage({
        viewport: { width, height: 740 },
      });
      const requests = [];
      reader.on("request", (request) => requests.push(request.url()));
      await reader.goto(link);
      const modal = reader.getByRole("dialog");
      await expect(modal.locator("pre")).toHaveText(sql);
      await expect(reader.locator(".results")).toContainText("72675", {
        timeout: 60000,
      });
      expect(
        await modal.evaluate((el) => el.scrollWidth <= el.clientWidth),
      ).toBe(true);
      await modal.getByText("Load into editor").click();
      await expect(reader.locator(".cm-content")).toContainText("café 🌲");
      await expect(reader.locator(".results tbody tr")).toHaveCount(0);
      await expect(reader).toHaveURL(url.origin + "/demo");
      await reader.getByRole("button", { name: "Run SQL" }).click();
      await expect(reader.locator(".results td").first()).toHaveText("36");
      expect(
        requests.some((value) => value.includes(link.split("#")[1].slice(7))),
      ).toBe(false);
      await reader.goto(url.origin + "/demo#sql=v1._w");
      await expect(modal).toContainText("Invalid SQL link");
      await modal.getByText("Keep editor").click();
      await expect(reader.locator(".results td").first()).toHaveText("36");
      await reader.close();
      console.log(
        width,
        "SQL link review, explicit execution and invalid link passed",
      );
    }
    await button("Files").click();
    const saving = page.waitForEvent("download");
    await button("Save .pga copy").click();
    const file = await (await saving).path();
    await button("Files").click();
    await page.getByLabel("Open a trusted .pga file").setInputFiles(file);
    const picker = page.getByLabel("Open branch", { exact: true });
    await expect(picker).toHaveValue("main", { timeout: 35000 });
    await picker.selectOption("preview");
    await expect(
      page.getByRole("dialog").getByText(/Snapshots .*before-prices/),
    ).toBeVisible({ timeout: 35000 });
    await picker.selectOption("main");
    await expect(button("Replace workspace")).toBeEnabled({ timeout: 35000 });
    await button("Replace workspace").click();
    await expect(
      page.locator(".workspace-title").getByText(/Local copy/),
    ).toBeVisible();
    await button("Branches").click();
    await expect(recover).toBeEnabled();
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    await recover.click();
    const name = page.getByLabel("Recovery branch name");
    await name.fill("preview");
    await expect(button("Restore and switch")).toBeDisabled();
    await name.fill("recovered");
    await button("Restore and switch").click();
    await expect(button("recovered")).toBeEnabled();
    await button("Compare").click();
    await expect(page.locator("select[name=branch]")).toHaveValue("preview");
    await page.locator("select[name=table]").selectOption("shows");
    await button("Compare rows").click();
    await expect(result.getByText("+ recovered", { exact: true })).toHaveCount(
      2,
    );
    await expect(result.getByText("− preview", { exact: true })).toHaveCount(2);
    await expect(
      result
        .locator("tr")
        .filter({ hasText: "+ recovered" })
        .filter({ hasText: "17:00" })
        .locator("td")
        .last(),
    ).toHaveText("35");
    await expect(
      result
        .locator("tr")
        .filter({ hasText: "− preview" })
        .filter({ hasText: "17:00" })
        .locator("td")
        .last(),
    ).toHaveText("40");
    console.log(
      width,
      "saved, reopened and recovered preview prices without changing the source",
    );
    if (width === 1370 && process.argv[3]) {
      const lab = await browser.newPage();
      await lab.goto(new URL("demo/", process.argv[3]).href);
      await expect(lab.locator(".results")).toContainText("72675", {
        timeout: 60000,
      });
      await lab.getByRole("button", { name: "Examples" }).click();
      await lab.getByRole("menuitem", { name: "Raise ticket prices" }).click();
      await lab.getByRole("button", { name: "Run SQL" }).click();
      await expect(lab.locator(".results tbody tr")).toHaveCount(2);
      await lab.getByRole("button", { name: "Files" }).click();
      const download = lab.waitForEvent("download");
      await lab.getByRole("button", { name: "Save .pga copy" }).click();
      const path = await (await download).path();
      const bin =
        process.env.PGARBOR_BIN ||
        fileURLToPath(new URL("../../target/debug/pgarbor", import.meta.url));
      for (const [branch, expected] of [
        ["main", 35],
        ["preview", 40],
      ]) {
        const output = execFileSync(
          bin,
          [
            "--json",
            "exec",
            path,
            "-b",
            branch,
            "-c",
            "SELECT price FROM shows WHERE id=2",
          ],
          { encoding: "utf8" },
        );
        expect(JSON.parse(output).statements[0].rows).toEqual([[expected]]);
      }
      await button("Files").click();
      await page.getByLabel("Open a trusted .pga file").setInputFiles(path);
      await expect(button("Replace workspace")).toBeEnabled({ timeout: 35000 });
      await button("Replace workspace").click();
      await expect(
        page.getByRole("heading", { name: path.split("/").pop() }),
      ).toBeVisible();
      await button("Compare").click();
      await page.locator("select[name=table]").selectOption("shows");
      await button("Compare rows").click();
      await expect(result.getByText("+ main", { exact: true })).toHaveCount(2);
      await lab.close();
      console.log(
        "Site snapshot, CLI prices and editor branch comparison passed",
      );
    }
    await checkCsv(page, url, width);
    await page.close();
    console.log(
      width,
      "festival launch, stage sales, diff and selected SQL passed",
    );
  }
} finally {
  await browser.close();
}
