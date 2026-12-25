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
    await click("Activity");
    await expect(page.getByText("Compared shows")).toBeVisible();
    expect(errors).toEqual([]);
    await page.close();
    console.log(width, "SQL, branch isolation, diff and activity passed");
  }
} finally {
  await browser.close();
}
