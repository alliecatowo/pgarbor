// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { cleanup } from "./cloud-test-cleanup.mjs";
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
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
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
    const username = "sql" + randomBytes(7).toString("hex");
    const signup = await api.post("/api/free/sign-up/email", {
      headers: origin,
      data: { username, password },
    });
    expect(signup.ok(), "Signup HTTP " + signup.status()).toBe(true);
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
    page.setDefaultNavigationTimeout(30000);
    page.on("dialog", (d) => d.accept());
    const click = async (name) => {
      await page.getByRole("button", { name, exact: true }).click();
      await expect(page.getByRole("dialog").getByRole("status")).toHaveCount(0);
    };
    const post = (data) => api.post("/api/free/teams", { headers, data });
    const list = async () =>
      (await api.get("/api/free/teams", { headers })).json();
    return { page, api, click, headers, post, list, username };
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
  if (process.argv.includes("--sso")) {
    await a.page.keyboard.press("Escape");
    await a.click("Organizations & teams");
    await a.page.getByText("Organization SSO", { exact: true }).click();
    await expect(a.page.getByText(/Personal accounts .1./)).toBeVisible();
    await expect(a.page.getByLabel("Owner password for SSO")).toHaveCount(0);
    await a.page.getByText("People & access (1)", { exact: true }).click();
    await expect(
      a.page.getByText("Personal account", { exact: true }),
    ).toBeVisible();
    await a.click("Remove from all teams");
    const policy = async (label) => {
      await a.page.getByLabel("Owner password for SSO").fill(password);
      await a.click(label);
    };
    await policy("Require SSO for teams");
    await expect(a.page.getByText("Required for teams")).toBeVisible();
    const invitation = {
      action: "invite",
      target: teams[0].id,
      code: (await (await b.post({ action: "code" })).json()).code,
    };
    expect((await a.post(invitation)).status()).toBe(409);
    expect((await b.list()).members).toEqual([]);
    await policy("Allow personal invitations");
    await expect(a.page.getByText("Required for teams")).toHaveCount(0);
    expect((await a.post(invitation)).status()).toBe(204);
    console.log(
      "Mobile SSO policy blocked personal invitations and preserved unused codes",
    );
  } else if (process.argv.includes("--reviews")) {
    await a.page.keyboard.press("Escape");
    await a.click("Database previews");
    await a.page.getByLabel("Preview name").fill("checkout");
    await a.click("Create preview");
    await a.click("Open preview");
    await a.click("Migrations");
    await a.page.getByLabel("Add SQL files").setInputFiles({
      name: "private.sql",
      mimeType: "text/plain",
      buffer: Buffer.from("CREATE TABLE venue(id int);"),
    });
    await a.page.getByRole("button", { name: "Test files" }).click();
    await a.page.getByRole("button", { name: "Save tested result" }).click();
    await expect(a.page.getByText(/Saved tested migrations/)).toBeVisible();
    await a.click("Projects");
    await a.click("Team reviews");
    const include = a.page.getByLabel(/Share the migration receipt/);
    await expect(include).not.toBeChecked();
    await include.check();
    await a.page.getByLabel("Reviewer", { exact: true }).selectOption(target);
    await a.page.getByLabel("Review password").fill(password);
    await a.click("Request review");
    await expect(a.page.getByText("Awaiting review")).toBeVisible();
    await b.page.reload();
    await b.click("1 preview needs review");
    const [review] = (await b.list()).reviews;
    expect(review.name).toBe("checkout");
    expect(review.receipt.revision).toBe(2);
    expect(JSON.stringify(review.receipt)).not.toContain("private.sql");
    const data = {
      review: review.id,
      branch: "review",
      sql: "SELECT * FROM cloud_test",
      save: false,
    };
    const headers = { ...b.headers, "x-revision": "2" };
    const query = (extra = {}) =>
      b.api.post("/api/free/reviews/query", {
        headers,
        data: { ...data, ...extra },
      });
    expect((await query({ save: true })).status()).toBe(403);
    expect((await query({ preview: review.preview })).status()).toBe(400);
    expect(
      (
        await b.api.get("/api/free/previews?id=" + review.preview, { headers })
      ).status(),
    ).toBe(404);
    await a.page.evaluate(() => {
      Object.defineProperty(navigator, "clipboard", {
        value: {
          writeText: async (text) => {
            window.reviewLink = text;
          },
        },
      });
    });
    await a.click("Copy review link");
    const link = await a.page.evaluate(() => window.reviewLink);
    expect(link).toBe(baseURL + "/console#review=" + review.id);
    const wrong = await a.page.context().newPage();
    await wrong.goto(link);
    await expect(wrong.getByText(/This review ended or belongs/)).toBeVisible();
    await expect(wrong.getByText("checkout")).toHaveCount(0);
    await wrong.close();
    await b.page.context().clearCookies();
    await b.page.goto("about:blank");
    await b.page.goto(link);
    await expect(
      b.page.getByRole("heading", { name: "Sign in to review" }),
    ).toBeVisible();
    await b.page.getByLabel("Username", { exact: true }).fill(b.username);
    await b.page.getByLabel("Password", { exact: true }).fill(password);
    await b.click("Sign in");
    await expect(b.page.getByText("Migration receipt included")).toBeVisible();
    await expect(b.page.getByText("Revision 2", { exact: true })).toBeVisible();
    await expect(b.page.getByText("Orchard Labs / QA")).toBeVisible();
    expect(
      await b.page.evaluate(() =>
        sessionStorage.getItem("pgarbor.pending-review"),
      ),
    ).toBeNull();
    await b.page.reload();
    await b.click("Review preview");
    await expect(
      b.page.getByText(/Preview review · Orchard Labs/),
    ).toBeVisible();
    await b.page.getByText(/Migration receipt · main · r2/).click();
    await expect(b.page.getByText(/Unlinked SQL/)).toBeVisible();
    const exported = b.page.waitForEvent("download");
    await b.page.getByRole("button", { name: "Export receipt" }).click();
    expect(
      JSON.parse(readFileSync(await (await exported).path(), "utf8")),
    ).toEqual(review.receipt);
    for (const name of ["Run & save", "New branch", "New snapshot"])
      await expect(
        b.page.getByRole("button", { name, exact: true }),
      ).toHaveCount(0);
    await b.page.getByLabel("Cloud branch").selectOption("review");
    await b.page.locator(".cm-content").click();
    await b.page.keyboard.press("ControlOrMeta+a");
    await b.page.keyboard.insertText(
      "UPDATE cloud_test SET id=99; SELECT * FROM cloud_test",
    );
    await b.click("Run");
    await expect(b.page.locator("td").first()).toHaveText("99");
    const response = await query();
    expect(response.status()).toBe(200);
    const check = await response.json();
    expect(check.results[0].rows).toEqual([["41"]]);
    expect(check.remaining).toBe(117);
    const activity = await (
      await a.api.get("/api/free/activity", { headers: a.headers })
    ).json();
    expect(activity.used).toBe(2);
    expect(activity.events[0]).toMatchObject({
      preview: "checkout",
      reviewer: review.reviewer,
      team: "QA",
      branch: "review",
    });
    await b.page.getByLabel("Feedback for the owner").fill("Check the index");
    await b.click("Request changes");
    await expect(
      b.page.getByText("Revision 2 · Changes requested"),
    ).toBeVisible();
    await a.click("Refresh reviews");
    await expect(a.page.getByText("Check the index")).toBeVisible();
    await b.page
      .getByLabel("Feedback for the owner")
      .fill("Verified the query");
    await b.click("Approve revision");
    await expect(b.page.getByText("Revision 2 · Approved")).toBeVisible();
    await a.click("Refresh reviews");
    await expect(a.page.getByText("Verified the query")).toBeVisible();
    for (const page of [a.page, b.page])
      expect(
        await page.evaluate(
          () =>
            document.documentElement.scrollWidth <= innerWidth &&
            Array.from(document.querySelectorAll("[role=dialog]")).every(
              (el) => el.scrollWidth <= el.clientWidth + 1,
            ),
        ),
      ).toBe(true);
    await a.click("End review");
    await expect(a.page.getByText("Verified the query")).toHaveCount(0);
    expect((await query()).status()).toBe(403);
    await b.click("Run");
    await expect(b.page.getByText(/This review ended/)).toBeVisible();
    await b.page.goto("about:blank");
    await b.page.goto(link);
    await expect(
      b.page.getByText(/This review ended or belongs/),
    ).toBeVisible();
    await b.click("Back to projects");
    await expect(
      b.page.getByRole("button", { name: "Organizations & teams" }),
    ).toBeVisible();
    console.log(
      "Private review link, sign-in, wrong account and revoked link passed",
    );
    console.log(
      "Mobile team review, disposable writes, quota attribution, decisions, feedback and revocation passed",
    );
    const fresh = await (await b.post({ action: "code" })).json();
    expect(
      (
        await a.post({ action: "invite", target: second.id, code: fresh.code })
      ).status(),
    ).toBe(204);
    expect(
      (
        await a.post({
          action: "review",
          target,
          preview: review.preview,
          revision: 2,
          password,
        })
      ).status(),
    ).toBe(204);
    const active = (await b.list()).reviews[0];
    expect((await b.post({ action: "remove-person", target })).status()).toBe(
      409,
    );
    await a.page.keyboard.press("Escape");
    await a.click("Access review");
    await a.click("People");
    const entries = a.page.getByRole("list", { name: "Project access" });
    await expect(entries).toContainText(b.username);
    await expect(entries).toContainText("Preview review");
    await expect(entries).toContainText("Invitation");
    const [file] = await Promise.all([
      a.page.waitForEvent("download"),
      a.click("Export full review"),
    ]);
    const baseline = JSON.parse(readFileSync(await file.path(), "utf8"));
    expect(baseline.accountTag).toMatch(/^[a-f0-9]{64}$/);
    expect(
      JSON.stringify(baseline).includes(a.headers["x-workspace-owner"]),
    ).toBe(false);
    await a.page.keyboard.press("Escape");
    await a.click("Organizations & teams");
    await a.page.getByText("People & access (1)", { exact: true }).click();
    const person = a.page.locator("section").filter({
      has: a.page.getByRole("button", { name: "Remove from all teams" }),
    });
    await expect(person).toContainText(b.username);
    await expect(person).toContainText("Invitation pending");
    await expect(person).toContainText("Review · checkout");
    expect(
      await a.page
        .getByRole("dialog")
        .evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
    ).toBe(true);
    await a.click("Remove from all teams");
    await expect(a.page.getByText(/People & access/)).toHaveCount(0);
    expect((await b.list()).members).toEqual([]);
    expect((await b.list()).reviews).toEqual([]);
    expect((await query({ review: active.id })).status()).toBe(403);
    await a.page.keyboard.press("Escape");
    await a.click("Access review");
    await expect(
      a.page.getByText("No team memberships or external grants."),
    ).toBeVisible();
    await a.page.getByText("Compare with an earlier review").click();
    const earlier = a.page.getByLabel("Earlier access review");
    const load = (report) =>
      earlier.setInputFiles({
        name: "review.json",
        mimeType: "application/json",
        buffer: Buffer.from(JSON.stringify(report)),
      });
    const missing = a.page.getByRole("list", { name: "No longer listed" });
    const sent = [];
    const watch = (req) => {
      if (req.method() !== "GET") sent.push(req.method());
    };
    a.page.on("request", watch);
    await earlier.setInputFiles(await file.path());
    await expect(missing.locator("li")).toHaveCount(baseline.grants.length);
    await expect(missing).toContainText("Invitation");
    await expect(missing).toContainText("Preview review");
    await expect(missing).toContainText(b.username);
    expect(
      await a.page
        .getByRole("dialog")
        .evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
    ).toBe(true);
    await load({ ...baseline, accountTag: "0".repeat(64) });
    await expect(a.page.getByRole("alert")).toContainText("valid review");
    await expect(missing).toHaveCount(0);
    await load({ ...baseline, accountTag: undefined });
    await expect(missing).toHaveCount(0);
    await a.page.getByLabel(/older file has no account fingerprint/).check();
    await expect(missing).toContainText(b.username);
    await a.click("Clear comparison");
    await expect(missing).toHaveCount(0);
    a.page.off("request", watch);
    expect(sent).toEqual([]);
    await file.delete();
    console.log(
      "Local offboarding comparison, account mismatch, legacy export and clearing passed",
    );
    console.log(
      "Owner removed a reviewer and pending invitation across teams, and the old SQL grant stopped working",
    );
  } else if (process.argv.includes("--editing")) {
    await a.page.getByLabel("Confirm sharing password").fill(password);
    const duration = a.page.getByLabel("Access duration");
    await expect(duration).toHaveValue("60");
    await duration.selectOption("15");
    await a.click("Grant editor access");
    await expect(a.page.getByText("Revoke editing")).toBeVisible();
    await a.page.keyboard.press("Escape");
    await a.click("Cloud SQL");
    const manage = async (action) => {
      await a.click("Branch protection");
      await a.page.getByLabel("Confirm owner password").fill(password);
      await a.click(action);
      await expect(a.page.getByLabel("Confirm owner password")).toHaveCount(0);
    };
    await manage("Protect branch");
    await expect(a.page.getByText("Owner-only saves · main")).toBeVisible();
    await expect(
      a.page.getByRole("button", { name: "Run & save" }),
    ).toBeEnabled();
    expect(
      (
        await b.api.post("/api/free/branch-protection", {
          headers: { ...a.headers, "x-revision": String(revision) },
          data: { action: "protect", branch: "review", password },
        })
      ).status(),
    ).toBe(409);
    await b.click("Refresh teams");
    const { editor, recipient, editorExpires } = (await b.list()).members[0];
    expect(Math.abs(editorExpires - Date.now() / 1000 - 900)).toBeLessThan(120);
    expect(editor).toBeTruthy();
    const query = (c, head, sql = "SELECT * FROM cloud_test", save = false) =>
      c.api.post("/api/free/teams/query", {
        headers: { ...c.headers, "x-revision": String(head) },
        data: { editor, branch: "review", sql, save },
      });
    expect((await query(a, revision)).status()).toBe(403);
    expect(
      (await b.post({ action: "download", target, revision })).status(),
    ).toBe(404);
    await b.page.getByRole("button", { name: "Open shared Cloud SQL" }).click();
    await expect(b.page.getByText(/Team editor · Orchard Labs/)).toBeVisible();
    await expect(b.page.getByText("Owner-only saves · main")).toBeVisible();
    const button = (name) => b.page.getByRole("button", { name, exact: true });
    await expect(button("Run & save")).toBeDisabled();
    await expect(button("New snapshot")).toBeDisabled();
    await expect(button("New branch")).toBeEnabled();
    await expect(button("Branch protection")).toHaveCount(0);
    expect(
      (
        await b.api.post("/api/free/teams/query", {
          headers: { ...b.headers, "x-revision": String(revision) },
          data: {
            editor,
            branch: "main",
            sql: "DELETE FROM cloud_test",
            save: true,
          },
        })
      ).status(),
    ).toBe(423);
    await b.page.getByLabel("Cloud branch").selectOption("review");
    await expect(button("Run & save")).toBeEnabled();
    await manage("Remove protection");
    await expect(a.page.getByText("Owner-only saves · main")).toHaveCount(0);
    await b.page.locator(".cm-content").click();
    await b.page.keyboard.press("ControlOrMeta+a");
    const write = "UPDATE cloud_test SET id=id+1; SELECT * FROM cloud_test";
    await b.page.keyboard.insertText(write);
    await b.click("Run & save");
    await expect(b.page.locator("td").first()).toHaveText("42");
    expect((await query(b, revision, write, true)).status()).toBe(409);
    for (let step = 1; step <= 2; step++)
      expect((await query(b, revision + step, write, true)).status()).toBe(200);
    expect(
      (await (await query(b, revision + 3)).json()).results[0].rows,
    ).toEqual([["44"]]);
    const activity = await (
      await a.api.get("/api/free/activity", { headers: a.headers })
    ).json();
    expect(activity.used).toBe(1); // Only the owner opening Cloud SQL
    expect(
      activity.events.filter(
        (e) =>
          e.editor === recipient &&
          e.branch === "review" &&
          e.operation === "save" &&
          e.team === "QA",
      ),
    ).toHaveLength(3);
    const { checkpoint } = await a.list();
    expect(checkpoint.id).toBeGreaterThan(0);
    const restore = {
      action: "restore-checkpoint",
      checkpoint: checkpoint.id,
      revision,
    };
    expect((await a.post(restore)).status()).toBe(409);
    expect(
      (await b.post({ ...restore, revision: revision + 3 })).status(),
    ).toBe(409);
    await a.page.reload();
    await a.click("Organizations & teams");
    await a.page.getByRole("button", { name: "Restore and revoke" }).click();
    await expect(a.page.getByRole("dialog")).toHaveCount(0);
    expect((await query(b, revision + 4, write, true)).status()).toBe(403);
    expect((await a.list()).checkpoint).toBe(null);
    const restored = await a.api.get("/api/free/workspace", {
      headers: a.headers,
    });
    expect((await restored.body()).equals(bytes)).toBe(true);
    await a.click("Organizations & teams");
    await a.click("Delete organization");
    console.log(
      "Shared Cloud SQL, branch writes, stale revisions, editor attribution, protected restore and automatic revocation passed",
    );
  } else {
    await a.page.getByLabel("Confirm sharing password").fill(password);
    await a.page.getByLabel("Access duration").selectOption("240");
    await a.click("Share this save");
    await expect(a.page.getByText("Stop sharing")).toBeVisible();
    await b.click("Refresh teams");
    await expect(b.page.getByText("Download save")).toBeVisible();
    const shared = (await b.list()).members.find((m) => m.id === target);
    expect(Math.abs(shared.expires - Date.now() / 1000 - 14400)).toBeLessThan(
      120,
    );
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
  }
} finally {
  try {
    await cleanup(clients, origin, password);
  } finally {
    await browser.close();
  }
}
