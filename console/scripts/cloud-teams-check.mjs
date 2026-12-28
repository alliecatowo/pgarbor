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
    const page = await ctx.newPage();
    page.setDefaultTimeout(10000);
    page.on("dialog", (d) => d.accept());
    const click = async (name) => {
      await page.getByRole("button", { name, exact: true }).click();
      await expect(page.getByRole("dialog").getByRole("status")).toHaveCount(0);
    };
    const post = (data) => api.post("/api/free/teams", { headers, data });
    const list = async () =>
      (await api.get("/api/free/teams", { headers })).json();
    return { page, api, click, headers, post, list };
  }
  const a = await signup(),
    b = await signup();
  const bytes = Buffer.from(save_image());
  const saved = await a.api.put("/api/free/workspace", {
    headers: a.headers,
    data: bytes,
  });
  const revision = Number(saved.headers()["x-revision"]);
  expect(revision).toBeGreaterThan(0);
  for (const client of [a, b]) {
    await client.page.goto("/console");
    await client.click("Organizations & teams");
  }
  await a.page.getByLabel("Organization name").fill("Orchard Labs");
  await a.click("Create organization");
  await a.page.getByLabel("Team name").fill("QA");
  await a.click("Create team");
  await b.click("Join & review (0)");
  await b.click("Generate invitation code");
  const code = await b.page.getByTestId("team-code").innerText();
  await a.page.getByLabel("Teammate code").fill(code);
  await a.click("Invite");
  await expect(a.page.getByText("Invited", { exact: true })).toBeVisible();
  const { org, teams, members } = await a.list();
  const target = members[0].id;
  expect((await a.post({ action: "accept", target })).status()).toBe(409);
  expect(
    (await b.post({ action: "delete-org", target: org.id })).status(),
  ).toBe(409);
  expect(
    (await a.post({ action: "team", target: org.id, name: "Other" })).status(),
  ).toBe(204);
  const second = (await a.list()).teams.find((team) => team.id !== teams[0].id);
  expect(
    (await a.post({ action: "invite", target: second.id, code })).status(),
  ).toBe(409);
  const share = { action: "share", target, revision, password };
  expect((await a.post(share)).status()).toBe(409);
  await b.click("Refresh teams");
  await b.click("Accept invitation");
  expect((await a.post({ ...share, password: "wrong" })).status()).toBe(403);
  expect((await b.post(share)).status()).toBe(409);
  await a.click("Refresh teams");
  await a.page.getByText("Share Orchard", { exact: true }).click();
  await a.page.getByLabel("Confirm sharing password").fill(password);
  await a.click("Share this save");
  await expect(a.page.getByText("Stop sharing")).toBeVisible();
  await b.click("Refresh teams");
  await expect(b.page.getByText("Download save")).toBeVisible();
  for (const { page } of [a, b])
    expect(
      await page
        .getByRole("dialog")
        .evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
    ).toBe(true);
  const read = { action: "download", target, revision };
  expect((await a.post(read)).status()).toBe(404);
  expect((await b.post({ ...read, revision: revision + 1 })).status()).toBe(
    404,
  );
  expect((await (await b.post(read)).body()).equals(bytes)).toBe(true);
  await b.page.getByRole("button", { name: "Copy to my project" }).click();
  await expect(
    b.page.getByRole("button", { name: "Open database" }),
  ).toBeVisible();
  expect((await b.post({ ...read, action: "copy" })).status()).toBe(409);
  await a.click("Stop sharing");
  expect((await b.post(read)).status()).toBe(404);
  expect((await a.post(share)).status()).toBe(204);
  expect((await b.post(read)).status()).toBe(200);
  const update = await a.api.put("/api/free/workspace", {
    headers: {
      ...a.headers,
      "x-revision": String(revision),
      "x-project-name": "Fresh",
    },
    data: bytes,
  });
  expect(update.status()).toBe(204);
  expect((await b.post(read)).status()).toBe(404);
  expect((await b.list()).members[0].project).toBe(null);
  await a.click("Delete organization");
  expect((await b.list()).members).toEqual([]);
  expect(
    (
      await (
        await b.api.get("/api/free/workspace", { headers: b.headers })
      ).body()
    ).equals(bytes),
  ).toBe(true);
  console.log(
    "Team invitations, acceptance, access boundaries, file copy, revocation, next save and organization deletion passed",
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
