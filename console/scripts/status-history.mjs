// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { readFileSync } from "node:fs";
export async function checkStatusHistory(page, layout) {
  const endpoint = "**/api/free/status";
  const now = 1800000000;
  let age = 0;
  await page.route(endpoint, (route) =>
    route.fulfill({
      json: {
        now: now + age,
        samples: [
          { checked: now, console: 1, gateway: 0, compute: 1 },
          { checked: now - 7200, console: 0, gateway: 1, compute: 1 },
        ],
      },
    }),
  );
  await page.reload();
  await expect(page.locator(".service-title b")).toHaveText([
    "Passed",
    "Failed",
    "Passed",
  ]);
  await layout();
  await page.locator(".service-bars button").nth(22).click();
  await expect(
    page.locator(".service-list").getByText(/No samples/),
  ).toHaveCount(3);
  await page.evaluate(
    () =>
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: {
          writeText: async (value) => {
            window.copiedFeed = value;
          },
        },
      }) && true,
  );
  await page.getByRole("button", { name: "Copy feed URL" }).click();
  await expect(page.getByText("Feed URL copied")).toBeVisible();
  expect(await page.evaluate(() => window.copiedFeed)).toBe(
    "https://pgarbor.vercel.app/status.atom",
  );
  const events = page.locator(".check-events li");
  await expect(events.locator("strong")).toHaveText([
    "Check failed",
    "Monitoring resumed",
    "Monitoring gap",
    "Check failed",
  ]);
  await page.getByLabel("Show events for").selectOption("compute");
  await expect(events.locator("strong")).toHaveText([
    "Monitoring resumed",
    "Monitoring gap",
  ]);
  const [csv] = await Promise.all([
    page.waitForEvent("download"),
    page.getByText("Download all samples (CSV)").click(),
  ]);
  expect(
    readFileSync(await csv.path(), "utf8")
      .trim()
      .split("\r\n"),
  ).toEqual([
    "checked_utc,console,gateway,compute",
    new Date(now * 1000).toISOString() + ",1,0,1",
    new Date((now - 7200) * 1000).toISOString() + ",0,1,1",
  ]);
  await expect(
    page.locator('link[type="application/atom+xml"]'),
  ).toHaveAttribute("href", /\/status.atom$/);
  await layout();
  age = 901;
  await page.reload();
  await expect(page.locator(".service-title b")).toHaveText([
    "Unknown",
    "Unknown",
    "Unknown",
  ]);
  await page.unroute(endpoint);
}
