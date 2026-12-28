// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import init, {
  exec,
  fork_branch,
  save_image,
} from "../../demo/web/pkg/pgarbor_wasm.js";
const baseURL = process.argv[2] || "http://localhost:8149";
if (!["http://localhost:8149", "https://pgarbor.vercel.app"].includes(baseURL))
  throw Error("Unexpected host");
await init({
  module_or_path: readFileSync(
    new URL("../../demo/web/pkg/pgarbor_wasm_bg.wasm", import.meta.url),
  ),
});
expect(
  JSON.parse(
    exec("CREATE TABLE cloud_test(id int); INSERT INTO cloud_test VALUES (41)"),
  ).ok,
).toBe(true);
expect(JSON.parse(fork_branch("review", "main")).ok).toBe(true);
const browser = await chromium.launch({ channel: "chrome" });
const password = randomBytes(18).toString("hex");
const origin = { origin: baseURL };
const clients = [];
try {
  async function signup() {
    const ctx = await browser.newContext({
      baseURL,
      viewport: { width: 390, height: 844 },
    });
    const api = ctx.request;
    const signup = await api.post("/api/free/sign-up/email", {
      headers: origin,
      data: { username: "sql" + randomBytes(7).toString("hex"), password },
    });
    expect(signup.ok()).toBe(true);
    clients.push(ctx);
    const { owner } = await (await api.get("/api/free/me")).json();
    const headers = {
      ...origin,
      "x-workspace-owner": owner,
      "x-revision": "0",
      "x-project-name": "Orchard",
    };
    const saved = await api.put("/api/free/workspace", {
      headers,
      data: Buffer.from(save_image()),
    });
    expect(saved.status()).toBe(204);
    headers["x-revision"] = saved.headers()["x-revision"];
    return { ctx, api, headers };
  }
  const { ctx, api, headers } = await signup();
  const other = await signup();
  const query = (
    sql,
    save = false,
    branch = "review",
    client = api,
    h = headers,
  ) =>
    client.post("/api/free/workspace/query", {
      headers: h,
      data: { branch, sql, save },
    });
  const select = "SELECT id FROM cloud_test";
  const write = "UPDATE cloud_test SET id=42; " + select;
  expect((await query(select, false, "review", other.api)).status()).toBe(409);
  const discard = await query(write);
  console.log("Cloud SQL", discard.status());
  expect((await discard.json()).results.at(-1).rows).toEqual([["42"]]);
  expect(
    (
      await query("UPDATE cloud_test SET id=3; SELECT * FROM nonexistent", true)
    ).status(),
  ).toBe(422);
  expect((await query("BEGIN; DELETE FROM cloud_test", true)).status()).toBe(
    422,
  );
  expect((await (await query(select)).json()).results[0].rows).toEqual([
    ["41"],
  ]);
  const page = await ctx.newPage();
  page.setDefaultTimeout(15000);
  page.on("dialog", (d) => d.accept());
  await page.route("**/*.wasm", (route) => route.abort());
  await page.goto("/console");
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  await click("Cloud SQL");
  await page.getByLabel("Cloud branch").selectOption("review");
  await page.locator(".cm-content").click();
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.insertText(write);
  await click("Run & save");
  await expect(page.locator("td").first()).toHaveText("42");
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= innerWidth,
    ),
  ).toBe(true);
  expect((await query(write, true)).status()).toBe(409);
  const me = await (await api.get("/api/free/me")).json();
  expect(me.history).toHaveLength(1);
  headers["x-revision"] = String(me.project.revision);
  expect((await (await query(select)).json()).results[0].rows).toEqual([
    ["42"],
  ]);
  expect(
    (await (await query(select, false, "main")).json()).results[0].rows,
  ).toEqual([["41"]]);
  expect(
    (
      await (
        await query(select, false, "review", other.api, other.headers)
      ).json()
    ).results[0].rows,
  ).toEqual([["41"]]);
  console.log(
    "Hosted SQL without browser WASM, discard, atomic failures, commit, history, isolation and stale writes passed",
  );
} finally {
  try {
    for (const ctx of clients) {
      const result = await ctx.request.post("/api/free/delete-user", {
        headers: origin,
        data: { password },
      });
      console.log("Test account deletion", result.status());
      expect(result.ok()).toBe(true);
    }
  } finally {
    await browser.close();
  }
}
