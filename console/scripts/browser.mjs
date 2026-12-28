import { chromium, expect } from "@playwright/test";
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
try {
  for (const width of [1370, 390, 320]) {
    const page = await browser.newPage({ viewport: { width, height: 940 } });
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    await page.goto(process.argv[2] || "http://127.0.0.1:3000");
    const click = (name) => page.getByRole("button", { name }).click();
    await expect(page.getByText("Velvet Circuit").first()).toBeVisible({
      timeout: 60000,
    });
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    await click("Chart");
    const bars = page.locator(".result-chart li");
    await expect(bars).toHaveCount(6);
    await expect(bars.first().locator("strong")).toHaveText("47475");
    await page.getByLabel("Filter loaded rows").fill("velVET");
    await expect(bars).toHaveCount(1);
    await page.getByRole("combobox", { name: "Value" }).selectOption("3");
    await expect(bars.first().locator("strong")).toHaveText("1055");
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    await expect(page.getByRole("button", { name: "Teams" })).toBeInViewport({
      ratio: 0.99,
    });
    await click("Clear filter");
    await click(/^Table$/);
    await expect(page.locator("tbody tr")).toHaveCount(6);
    // HTML option text normalizes whitespace. Quoted identifiers must survive.
    const editor = page.locator(".cm-content");
    await editor.click();
    await page.keyboard.press("ControlOrMeta+a");
    await page.keyboard.insertText(
      'CREATE TABLE "ticket  sales" (n int); SELECT 42 AS ready;',
    );
    await click("Run SQL");
    await expect(page.locator("td").first()).toHaveText("42");
    await click("New branch");
    await page.getByLabel("Branch name").fill("ticket-price");
    await click("Create branch");
    const switcher = page.getByRole("button", {
      name: "Switch branch, current branch ticket-price",
    });
    await expect(switcher).toBeEnabled();
    await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
    await expect(switcher).toBeInViewport({ ratio: 0.99 });
    await switcher.click();
    await page.getByRole("menuitem", { name: /^main/ }).click();
    await page
      .getByRole("button", { name: "Switch branch, current branch main" })
      .click();
    await page.getByRole("menuitem", { name: /^ticket-price/ }).click();
    await expect(switcher).toBeEnabled();
    await click("Examples");
    await page.getByText("Raise one ticket price").click();
    await click("Run SQL");
    await expect(page.locator("td").last()).toHaveText("25");
    await click("Compare");
    await expect(
      page.locator('select[name=table] option[value="ticket  sales"]'),
    ).toHaveCount(1);
    await page.locator("select[name=table]").selectOption("shows");
    await click("Compare rows");
    await expect(
      page.getByText("+ ticket-price", { exact: true }),
    ).toBeVisible();
    await click("Branches");
    await page.getByText("Switch", { exact: true }).click();
    await click("Examples");
    await page.getByText("Browse shows").click();
    await click("Run SQL");
    await expect(
      page
        .locator("tbody tr")
        .filter({ hasText: "16:30" })
        .locator("td")
        .last(),
    ).toHaveText("20");
    await editor.click();
    await page.keyboard.press("ControlOrMeta+a");
    await page.keyboard.insertText("BEGIN;");
    await click("Run SQL");
    await expect(
      page.getByRole("button", { name: "Roll back transaction" }),
    ).toBeVisible();
    await expect(
      page.getByRole("button", { name: /Switch branch, current branch/ }),
    ).toBeDisabled();
    const run = page.getByRole("button", { name: "Run SQL" });
    await run.scrollIntoViewIfNeeded();
    await expect(run).toBeInViewport({ ratio: 0.99 });
    await editor.click();
    await page.keyboard.press("ControlOrMeta+a");
    await page.keyboard.insertText("COMMIT;");
    await run.click();
    await expect(
      page.getByRole("button", { name: "Roll back transaction" }),
    ).toHaveCount(0);
    await editor.click();
    await page.keyboard.press("ControlOrMeta+a");
    await page.keyboard.insertText(
      "SELECT -5 AS delta UNION ALL SELECT 0 UNION ALL SELECT 10 UNION ALL SELECT NULL;",
    );
    await run.click();
    await click("Chart");
    await expect(bars.locator("strong")).toHaveText(["-5", "0", "10", "NULL"]);
    await click("Activity");
    await expect(page.getByText("Compared shows")).toBeVisible();
    await click("Teams");
    const planner = page.getByRole("region", { name: "Plan comparison" });
    await expect(planner.getByRole("status")).toContainText("Builder fits");
    await click("Yearly");
    await expect(planner.getByText("$120 / year")).toBeVisible();
    await expect(planner.getByText("$290 / year")).toBeVisible();
    const seats = planner.getByRole("spinbutton", {
      name: "Organization members",
    });
    await seats.fill("4");
    await expect(planner.getByRole("status")).toContainText("Team fits");
    await expect(planner.getByText("Near limit")).toBeVisible();
    await seats.fill("6");
    await expect(planner.getByRole("status")).toContainText("more capacity");
    await seats.fill("");
    await expect(planner.getByRole("status")).toContainText("Enter valid");
    await planner.getByRole("button", { name: "Reset" }).click();
    await expect(planner.getByText("$12 / month")).toBeVisible();
    expect(
      await planner.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBe(width);
    expect(errors).toEqual([]);
    await page.close();
    console.log(
      width,
      "SQL, filters, signed charts, branch isolation, diff, activity and pricing passed",
    );
  }
} finally {
  await browser.close();
}
