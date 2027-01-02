// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { monitors } from "../app/(site)/integrations/monitors.ts";
import { sampleText } from "../app/(site)/integrations/sample.ts";
import { access } from "node:fs/promises";
export async function checkMonitors(page, layout, checkGuide) {
  const links = await page
    .locator(".directory>a")
    .evaluateAll((nodes) => nodes.map((n) => n.getAttribute("href")));
  for (const m of monitors) {
    const path = "/integrations/" + m.slug;
    expect(links).toContain(path);
    await access("ops/hosted/" + m.asset);
    expect((await page.goto(path)).status()).toBe(200);
    await expect(page.locator("main h1")).toHaveText(m.headline);
    await expect(page.locator("main pre").first()).toHaveText(m.command);
    for (const href of await page
      .locator('main a[href^="/docs/"]')
      .evaluateAll((nodes) => nodes.map((n) => n.getAttribute("href"))))
      checkGuide(href);
    const box = page.getByRole("region", { name: "Metrics inspector" });
    await expect(box.getByRole("status")).toHaveText("2 matching conditions");
    await layout();
    if (m.slug !== "grafana") continue;
    const incoming = [];
    const record = (req) => {
      if (req.method() !== "GET" || req.url().includes("private_marker"))
        incoming.push(req.method());
    };
    page.on("request", record);
    try {
      const load = (text) =>
        box.getByLabel("Open metrics file").setInputFiles({
          name: "private_marker.prom",
          mimeType: "text/plain",
          buffer: Buffer.from(text),
        });
      await load(
        sampleText
          .replace("requests_today 84", "requests_today 108")
          .replace(/2000000000/g, "4102444800"),
      );
      await expect(box.getByRole("status")).toHaveText("3 matching conditions");
      await expect(box).toContainText("Daily SQL usage");
      await expect(box).toContainText("108 / 120");
      await box.getByText("Save a sample with curl").click();
      await layout();
      for (const invalid of [
        "private_marker",
        sampleText + sampleText,
        "x".repeat(65537),
      ]) {
        await load(invalid);
        await expect(box.getByRole("alert")).toBeVisible();
        await expect(box).not.toContainText("108 / 120");
        await expect(box).not.toContainText("private_marker");
      }
      await box.getByText("Reset to example").click();
      await expect(box).toContainText("Example data");
      expect(incoming).toEqual([]);
    } finally {
      page.off("request", record);
    }
  }
  console.log(
    "Monitoring setup pages, private samples, thresholds, invalid files and reset passed",
  );
}
