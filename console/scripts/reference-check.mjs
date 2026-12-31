// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";

export async function checkReference(page, layout) {
  const lab = page.getByRole("region", { name: "SQL request builder" });
  const run = lab.getByRole("button", { name: "Run locally" });
  const format = lab.getByLabel("Request format");
  const params = lab.getByLabel("Parameters · JSON");
  const editor = lab.getByLabel("SQL query");
  const code = lab.locator("pre");
  const calls = [];
  const record = (r) => {
    if (
      new URL(r.url()).pathname.startsWith("/api/") ||
      r.url().includes("ref_probe") ||
      r.postData()?.includes("ref_probe")
    )
      calls.push(r.method());
  };
  page.on("request", record);
  await run.click();
  await expect(lab.locator("td").first()).toHaveText("42", { timeout: 45000 });
  await params.fill("[42]");
  await expect(run).toBeDisabled();
  await expect(lab.locator("td")).toHaveCount(0);
  await params.fill(JSON.stringify(["O'Brien", null]));
  await editor.fill("SELECT $1::text AS ref_probe, $2::int AS number");
  await run.click();
  await expect(lab.locator("td").first()).toHaveText("O'Brien");
  await lab.getByLabel("Server branch").fill("review");
  for (const [language, match] of Object.entries({
    curl: "--data-raw",
    node: "@pgarbor/cloud",
    python: "None",
    rust: "None",
    go: "nil",
    vercel: "getVercelOidcToken",
    json: "ref_probe",
  })) {
    await format.selectOption(language);
    await expect(code).toContainText(match);
    await expect(code).toContainText("review");
    await layout();
  }
  expect(JSON.parse(await code.innerText()).params).toEqual(["O'Brien", null]);
  await params.fill("");
  await editor.fill(
    "CREATE TABLE ref_probe(id int); INSERT INTO ref_probe VALUES (7); SELECT * FROM ref_probe",
  );
  await run.click();
  await expect(lab.locator("td").first()).toHaveText("7");
  await editor.fill("SELECT * FROM ref_probe");
  await run.click();
  await expect(lab.getByRole("alert")).toContainText("ref_probe");
  await lab.getByRole("button", { name: "Reset example" }).click();
  await expect(lab.getByLabel("Server branch")).toHaveValue("main");
  const search = page.getByLabel("Filter SQL reference");
  await search.fill("409");
  await expect(page.locator("#fields dt")).toHaveCount(1);
  await expect(page.locator("#fields dd")).toContainText("Reconcile");
  await search.fill("");
  page.off("request", record);
  expect(calls).toEqual([]);
  console.log(
    page.viewportSize().width,
    "API reference parameter binding, seven code formats, isolation, search and local-only requests passed",
  );
}
