// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createServer } from "node:http";
import { once } from "node:events";
import { spawn } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync, readdirSync, mkdtempSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { randomBytes, randomUUID } from "node:crypto";
import { chromium } from "@playwright/test";
import { keycloak } from "./keycloak.mjs";
import worker from "../free/worker.mjs";
import { checkRegistry } from "./setup-workplace.mjs";
import { registry, workplaceSession } from "../free/workplace.mjs";

const db = new DatabaseSync(":memory:");
const base = new URL("../free/", import.meta.url);
for (const f of [
  "schema.sql",
  ...readdirSync(new URL("migrations/", base))
    .filter((f) => f.endsWith(".sql"))
    .sort()
    .map((f) => "migrations/" + f),
])
  db.exec(readFileSync(new URL(f, base), "utf8"));
const tenants = ["studio", "forest"].map((slug) => {
  const org = randomUUID();
  db.prepare(
    "INSERT INTO user(id,name,email,emailVerified,createdAt,updatedAt) VALUES(?,?,?,0,0,0)",
  ).run(slug, slug, slug + "@example.invalid");
  db.prepare("INSERT INTO cloud_org VALUES(?,?,?)").run(org, slug, slug);
  db.prepare("INSERT INTO cloud_team VALUES(?,?,?)").run(
    randomUUID(),
    org,
    "QA",
  );
  return { slug, org };
});
const ui = process.argv.includes("--console");
const env = {
  ORIGIN: ui ? "http://localhost:8149" : "https://cloud.example.invalid",
  AUTH_SECRET: randomBytes(32).toString("hex"),
  GATEWAY: randomUUID(),
  DB: {
    exec: (sql) => db.exec(sql),
    prepare: (sql) => ({
      bind: (...args) => {
        const st = db.prepare(sql);
        const all = () => {
          const results = st.all(...args);
          const meta = db
            .prepare(
              "SELECT changes() AS changes,last_insert_rowid() AS last_row_id",
            )
            .get();
          return { results, meta, success: true };
        };
        return { first: () => st.get(...args), all, run: all };
      },
    }),
    batch: (items) => items.map((item) => item.all()),
  },
};
const fileRoot = mkdtempSync(join(tmpdir(), "pgarbor-cloud-sso-"));
let provider, browser, server, next;
try {
  provider = await keycloak(
    (name) => join(fileRoot, name),
    env.ORIGIN,
    env.ORIGIN,
    true,
  );
  const configs = tenants.map((tenant, i) => {
    const e = i ? provider.second : provider.env;
    return {
      ...tenant,
      issuer: e.PGARBOR_OIDC_ISSUER,
      clientId: e.PGARBOR_OIDC_CLIENT_ID,
      clientSecret: e.PGARBOR_OIDC_CLIENT_SECRET,
    };
  });
  env.WORKPLACE_OIDC = JSON.stringify(configs);
  assert.equal(registry(env).size, 2);
  assert.equal((await checkRegistry(env.WORKPLACE_OIDC)).size, 2);
  assert.equal(
    registry({ WORKPLACE_OIDC: JSON.stringify([configs[0], configs[0]]) }).size,
    0,
  );
  browser = await chromium.launch({ channel: "chrome" });
  if (ui) {
    server = createServer(async (req, res) => {
      const chunks = [];
      for await (const part of req) chunks.push(part);
      const response = await worker.fetch(
        new Request(env.ORIGIN + req.url, {
          method: req.method,
          headers: req.headers,
          body: chunks.length ? Buffer.concat(chunks) : undefined,
        }),
        env,
      );
      res.writeHead(response.status, {
        ...Object.fromEntries(response.headers),
        "set-cookie": response.headers.getSetCookie(),
      });
      res.end(Buffer.from(await response.arrayBuffer()));
    });
    server.listen(8792, "127.0.0.1");
    await once(server, "listening");
    next = spawn(
      process.execPath,
      [
        "node_modules/next/dist/bin/next",
        "dev",
        "--hostname",
        "localhost",
        "--port",
        "8149",
      ],
      {
        env: {
          ...process.env,
          PGARBOR_SURFACE: "site",
          PGARBOR_FREE_GATEWAY: env.GATEWAY,
          PGARBOR_FREE_WORKER: "http://127.0.0.1:8792",
        },
        stdio: "ignore",
      },
    );
    for (let i = 0; i < 60; i++) {
      const state = await fetch(env.ORIGIN + "/api/free/providers")
        .then((res) => res.json())
        .catch(() => null);
      if (state?.sso) break;
      if (next.exitCode !== null || i === 59)
        throw Error("Local SSO console unavailable");
      await delay(500);
    }
    const page = await browser.newPage({
      ignoreHTTPSErrors: true,
      viewport: { width: 390, height: 844 },
    });
    page.setDefaultTimeout(15000);
    await page.goto(env.ORIGIN + "/console");
    await page.getByText("Sign in with SSO", { exact: true }).click();
    await page.getByLabel("Organization sign-in code").fill("studio");
    await page
      .getByRole("button", { name: "Continue to organization" })
      .click();
    await page.locator("#username").fill("lee");
    assert.equal(new URL(page.url()).origin, new URL(configs[0].issuer).origin);
    await page.locator("#password").fill(provider.password);
    await page.locator("#kc-login").click();
    await page.getByText(/Work profile · work/).waitFor();
    await page.getByRole("button", { name: "Organizations & teams" }).click();
    await page
      .getByRole("button", { name: "Generate invitation code" })
      .click();
    await page.getByTestId("team-code").waitFor();
    assert.equal(await page.getByRole("button", { name: "Manage" }).count(), 0);
    await page.keyboard.press("Escape");
    page.on("dialog", (d) => d.accept());
    await page.getByRole("button", { name: "Delete work profile" }).click();
    await page.getByText("Sign in with SSO", { exact: true }).waitFor();
    assert.equal(
      db.prepare("SELECT count(*) AS total FROM workplace").get().total,
      0,
    );
    console.log(
      "Mobile Next.js SSO, invitation code and profile removal passed",
    );
  } else {
    async function login(index, user) {
      const { slug, issuer } = configs[index];
      const cookies = new Map();
      let owner = "";
      async function send(path, body) {
        const headers = new Headers({
          "x-pgarbor-gateway": env.GATEWAY,
          "x-workspace-owner": owner,
          "x-pgarbor-client": user === "guest" ? "127.0.0.2" : "127.0.0.1",
        });
        if (body) {
          headers.set("origin", env.ORIGIN);
          headers.set("content-type", "application/json");
        }
        headers.set("cookie", [...cookies.values()].join("; "));
        const response = await worker.fetch(
          new Request(env.ORIGIN + "/api/free" + path, {
            method: body ? "POST" : "GET",
            headers,
            body: body ? JSON.stringify(body) : undefined,
          }),
          env,
        );
        for (const cookie of response.headers.getSetCookie()) {
          const pair = cookie.split(";")[0],
            name = pair.split("=")[0];
          assert.match(name, /^__Secure-pgarbor-free\./);
          if (pair.endsWith("=")) cookies.delete(name);
          else cookies.set(name, pair);
        }
        return response;
      }
      const start = await send("/login/sso-" + slug, {});
      assert.equal(start.status, 200);
      const url = new URL((await start.json()).url);
      assert.equal(url.origin, new URL(issuer).origin);
      assert.equal(url.searchParams.get("code_challenge_method"), "S256");
      assert.ok(url.searchParams.get("nonce"));
      const page = await browser.newPage({ ignoreHTTPSErrors: true });
      await page.route(env.ORIGIN + "/**", (route) =>
        route.fulfill({ body: "Returning to PGArbor" }),
      );
      await page.goto(url.href);
      await page.locator("#username").fill(user);
      await page.locator("#password").fill(provider.password);
      await page.locator("#kc-login").click();
      await page.waitForURL((u) => u.origin === env.ORIGIN, { timeout: 10000 });
      const callback = new URL(page.url());
      await page.close();
      assert.equal(callback.pathname, "/api/free/callback/sso-" + slug);
      const complete = await send("/callback/sso-" + slug + callback.search);
      assert.equal(complete.status, 303);
      const me = await send("/me");
      if (user === "guest") {
        assert.equal(me.status, 401);
        return;
      }
      assert.equal(complete.headers.get("location"), env.ORIGIN + "/console");
      assert.equal(me.status, 200);
      const account = await me.json();
      assert.equal(account.workplace.slug, slug);
      assert.match(account.username, /^work\.[a-f0-9]{24}$/);
      owner = account.owner;
      return { send, owner };
    }
    const studio = await login(0, "lee");
    const forest = await login(1, "lee");
    assert.notEqual(studio.owner, forest.owner);
    assert.equal(
      await workplaceSession(env.DB, registry(env), {
        user: { id: studio.owner },
        session: { createdAt: new Date(Date.now() - 3600001) },
      }),
      null,
    );
    assert.throws(
      () =>
        db
          .prepare(
            "INSERT INTO account(id,providerId,accountId,userId,createdAt,updatedAt) VALUES('test','credential','test',?,0,0)",
          )
          .run(studio.owner),
      /Incompatible identity/,
    );
    const again = await login(0, "lee");
    assert.equal(again.owner, studio.owner);
    await login(0, "guest");
    assert.equal(
      db.prepare("SELECT count(*) total FROM workplace").get().total,
      2,
    );
    assert.equal(
      db
        .prepare(
          "SELECT count(*) total FROM account WHERE accessToken IS NOT NULL OR refreshToken IS NOT NULL OR idToken IS NOT NULL",
        )
        .get().total,
      0,
    );
    for (const path of [
      "/workspace",
      "/initial-password",
      "/github",
      "/security",
      "/security/recovery",
      "/security/events",
      "/integrations",
    ])
      assert.equal((await studio.send(path, {})).status, 403);
    assert.equal(
      (await studio.send("/teams", { action: "organization", name: "Hidden" }))
        .status,
      403,
    );
    const add = db.prepare(
      "INSERT INTO team_member(id,team,recipient) SELECT ?,id,? FROM cloud_team WHERE org=?",
    );
    assert.throws(
      () => add.run(randomUUID(), studio.owner, tenants[1].org),
      /Wrong workplace/,
    );
    const id = randomUUID();
    db.prepare("INSERT INTO team_sso(org,id) VALUES(?,?)").run(
      tenants[0].org,
      randomUUID(),
    );
    assert.equal(add.run(randomUUID(), "forest", tenants[0].org).changes, 0);
    assert.equal(
      add.run(randomUUID(), forest.owner, tenants[0].org).changes,
      0,
    );
    add.run(id, studio.owner, tenants[0].org);
    assert.equal(
      (await studio.send("/teams", { action: "accept", target: id })).status,
      204,
    );
    assert.equal(
      (await (await forest.send("/teams")).json()).members.length,
      0,
    );
    const preview = randomUUID(),
      review = randomUUID();
    db.exec(
      "INSERT INTO workspace(owner,name,revision,image) VALUES('studio','Project',1,x'01')",
    );
    db.prepare(
      "INSERT INTO cloud_preview(id,owner,name,source_revision,image,expires) VALUES(?,'studio','proposal',1,x'01',unixepoch()+600)",
    ).run(preview);
    db.prepare(
      "INSERT INTO preview_review(id,member,preview,recipient,revision) VALUES(?,?,?,?,1)",
    ).run(review, id, preview, studio.owner);
    assert.equal(
      (await (await studio.send("/teams")).json()).reviews[0].name,
      "proposal",
    );
    assert.deepEqual((await (await forest.send("/teams")).json()).reviews, []);
    assert.equal((await (await studio.send("/me")).json()).pendingReviews, 1);
    assert.equal((await (await forest.send("/me")).json()).pendingReviews, 0);
    const feedback = {
      action: "decision",
      target: review,
      decision: "approved",
      note: "Verified",
    };
    assert.equal((await forest.send("/teams", feedback)).status, 409);
    assert.equal((await studio.send("/teams", feedback)).status, 204);
    assert.equal(
      (await studio.send("/teams", { action: "end-review", target: review }))
        .status,
      403,
    );
    env.WORKPLACE_OIDC = JSON.stringify([configs[1]]);
    assert.equal((await studio.send("/teams", feedback)).status, 401);
    assert.equal((await studio.send("/me")).status, 401);
    assert.equal((await forest.send("/me")).status, 200);
    db.prepare("DELETE FROM cloud_org WHERE id=?").run(tenants[1].org);
    assert.equal((await forest.send("/me")).status, 401);
    console.log(
      "Two Keycloak realms, repeat login, unverified identity denial, team isolation, token disposal, provider removal and organization deletion passed",
    );
  }
} finally {
  next?.kill("SIGTERM");
  server?.close();
  await browser?.close();
  provider?.stop();
  rmSync(fileRoot, { recursive: true, force: true });
}
