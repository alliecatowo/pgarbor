// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { readFile } from "node:fs/promises";
import { createHash } from "node:crypto";

export async function checkBenchmark(page, layout) {
  const lab = page.getByRole("region", { name: "Browser benchmark" });
  const start = lab.getByRole("button", { name: "Run benchmark" });
  const requests = [];
  const observe = (req) => {
    if (req.method() !== "GET" || req.url().includes("/api/"))
      requests.push(req.method());
  };
  page.on("request", observe);
  try {
    await page.route(
      "**/runtime/benchmark.js",
      async (route) => {
        // A valid query returning a different value must suppress the report.
        const source = await readFile("runtime/benchmark.js", "utf8");
        expect(source).toContain("WHERE id = 47");
        await route.fulfill({
          contentType: "text/javascript",
          body: source.replace("WHERE id = 47", "WHERE id = 48"),
        });
      },
      {
        times: 1,
      },
    );
    await start.click();
    await expect(lab.getByRole("alert")).toBeVisible({ timeout: 65000 });
    await expect(lab.getByRole("link")).toHaveCount(0);
    await start.click();
    const save = lab.getByRole("link", { name: "Download JSON" });
    await expect(save).toBeVisible({ timeout: 65000 });
    await layout();
    const [file] = await Promise.all([
      page.waitForEvent("download"),
      save.click(),
    ]);
    const report = JSON.parse(await readFile(await file.path(), "utf8"));
    await file.delete();
    expect(report.wasmSha256).toBe(
      createHash("sha256")
        .update(await readFile("public/runtime/demo/pkg/pgarbor_wasm_bg.wasm"))
        .digest("hex"),
    );
    expect(report.results.map((x) => x.expected)).toEqual([
      7, 450, 20, 7, 4500, 200,
    ]);
    for (const test of report.results) {
      expect(test.samplesMs).toHaveLength(30);
      expect(test.samplesMs.every((n) => Number.isFinite(n) && n >= 0)).toBe(
        true,
      );
      const sorted = test.samplesMs.toSorted((a, b) => a - b);
      expect(test.medianMs).toBe((sorted[14] + sorted[15]) / 2);
      expect(test.p95Ms).toBe(sorted[28]);
    }
    expect(requests).toEqual([]);
    console.log(
      page.viewportSize().width,
      "verified benchmark report",
      report.engine,
      report.results.map((r) => r.medianMs.toFixed(3)),
    );
  } finally {
    page.off("request", observe);
  }
}
