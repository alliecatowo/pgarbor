// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";

export async function checkCsv(page, url, width) {
  await page.goto(url.href);
  const button = (name) => page.getByRole("button", { name });
  const open = async () => {
    await button("Files").click();
    await button("Import CSV").click();
  };
  const dialog = page.getByRole("dialog", { name: "Import CSV" });
  const choose = (text) =>
    dialog.getByLabel("CSV file").setInputFiles({
      name: "sample.csv",
      mimeType: "text/csv",
      buffer: Buffer.from(text),
    });
  const submit = button("Import on new branch");
  const editor = page.locator(".cm-content");
  await expect(button("Files")).toBeEnabled({ timeout: 60000 });
  await editor.fill("SELECT 739 AS draft;");
  await open();
  const alert = dialog.getByRole("alert");
  for (const [text, error] of [
    ["code,name\n1", "number of fields"],
    ['a,b\n1,"unfinished', "quotes"],
    ["A B,a_b\n1,2", "distinct column"],
    ["a\n" + "1\n".repeat(1001), "data rows"],
    ["a\n" + "x".repeat(262144), "256 KiB"],
  ]) {
    await choose(text);
    await expect(alert).toContainText(error);
    await expect(submit).toBeDisabled();
  }
  await choose("id,name\n1,abc");
  await expect(submit).toBeEnabled();
  await button("Cancel").click();
  await expect(editor).toHaveText("SELECT 739 AS draft;");
  await open();
  const requests = [];
  const observe = (r) => {
    if (r.method() !== "GET" || r.url().includes("Canary504"))
      requests.push(r.method());
  };
  page.on("request", observe);
  const literal = "Canary504'); DROP TABLE shows; --";
  await choose(
    '\ufeffOrder ID,Note,Description\r\n001,"café, 🌲","two\nlines"\r\n002,' +
      literal +
      ",\r\n" +
      Array.from({ length: 90 }, (_, i) => [i, "=1+1", "text"].join(",")).join(
        "\r\n",
      ),
  );
  await expect(dialog).toContainText("92 rows");
  await expect(dialog.locator("th code").first()).toHaveText("order_id");
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(
    width,
  );
  await dialog.getByLabel("New table").fill("shows");
  await submit.click();
  await expect(alert).toContainText("table already exists");
  await dialog.getByLabel("New table").fill("orders_csv");
  await dialog.getByLabel("New branch").fill("main");
  await submit.click();
  await expect(alert).toContainText("branch already exists");
  await dialog.getByLabel("New branch").fill("csv-test");
  await submit.click();
  await expect(dialog).toBeHidden({ timeout: 35000 });
  await expect(button("Switch branch, current branch csv-test")).toBeEnabled();
  await expect(editor).toContainText('SELECT * FROM public."orders_csv"');
  const cells = page.locator(".results tbody tr").first().locator("td");
  await expect(cells).toHaveText(["001", "café, 🌲", "two lines"]);
  await expect(page.locator(".results")).toContainText(literal);
  await editor.fill("SELECT count(*) FROM orders_csv;");
  await button("Run SQL").click();
  await expect(page.locator(".results td").first()).toHaveText("92");
  page.off("request", observe);
  expect(requests).toEqual([]);
  await button("Activity").click();
  await expect(
    page.getByRole("region", { name: "Query history" }),
  ).not.toContainText(literal);
  const history = page.getByRole("region", { name: "Query history" });
  await history.getByLabel("Activity type").selectOption("Draft");
  await expect(history).toContainText("SELECT 739 AS draft;");
  await button("Files").click();
  const saving = page.waitForEvent("download");
  await button("Save .pga copy").click();
  const file = await (await saving).path();
  await button("Files").click();
  await page.getByLabel("Open a trusted .pga file").setInputFiles(file);
  const picker = page.getByLabel("Open branch", { exact: true });
  await picker.selectOption("csv-test", { timeout: 35000 });
  await button("Replace workspace").click();
  await expect(button("Switch branch, current branch csv-test")).toBeEnabled();
  await editor.fill("SELECT count(*) FROM orders_csv;");
  await button("Run SQL").click();
  await expect(page.locator(".results td").first()).toHaveText("92");
  await button("Branches").click();
  await button("Switch to preview").click();
  await expect(button("Switch branch, current branch preview")).toBeEnabled();
  await editor.fill("SELECT count(*) FROM orders_csv;");
  await button("Run SQL").click();
  await expect(page.locator(".results").getByRole("alert")).toContainText(
    "orders_csv",
  );
  console.log(
    width,
    "Local CSV preview, cancellation, validation, bound rows and branch isolation passed",
  );
}
