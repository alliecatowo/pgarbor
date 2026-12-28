// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { generateKeyPairSync, randomUUID, randomBytes } from "node:crypto";
import { sign } from "@octokit/webhooks-methods";
import { jwtVerify } from "jose";
import { reviews } from "../lib/reviews.ts";
import { webhook } from "../lib/review-webhook.ts";
import { reconcileReviews } from "./reconcile-reviews.mjs";
import { config, pull } from "./reviews.mjs";

export async function checkGitHubApp({
  web,
  pool,
  team,
  other,
  actor,
  id,
  worker,
  windowMode,
}) {
  const { publicKey, privateKey } = generateKeyPairSync("rsa", {
    modulusLength: 2048,
  });
  const secret = randomBytes(32).toString("hex");
  const rules = JSON.parse(config(team.id, actor.organizationId));
  rules[0].installation_id = "51";
  rules[0].migration_paths = ["db/app.sql"];
  const env = {
    PGARBOR_REVIEW_REPOS: JSON.stringify(rules),
    PGARBOR_REVIEW_APP_ID: "87",
    PGARBOR_REVIEW_PRIVATE_KEY: privateKey.export({
      type: "pkcs8",
      format: "pem",
    }),
    PGARBOR_REVIEW_WEBHOOK_SECRET: secret,
    PGARBOR_REVIEW_CLEANUP: "true",
  };
  const saved = { ...process.env };
  Object.assign(process.env, env);
  try {
    const origin = "https://example.org";
    const token = randomUUID();
    const fileToken = randomUUID();
    let fileReads = 0,
      wider = false;
    const migration = "SELECT 567 AS example;";
    let state = "open",
      sha = "a".repeat(40),
      issued = 0,
      offline = false,
      wrongScope = false;
    async function github(url, init) {
      assert.equal(init.redirect, "error");
      const auth = new Headers(init.headers).get("authorization");
      if (init.method === "POST") {
        assert.equal(
          url,
          "https://api.github.com/app/installations/51/access_tokens",
        );
        const { payload } = await jwtVerify(auth.split(" ")[1], publicKey, {
          algorithms: ["RS256"],
        });
        assert.equal(String(payload.iss), "87");
        const file = !!JSON.parse(init.body).permissions.contents;
        const permissions = file
          ? { contents: "read" }
          : { pull_requests: "read" };
        assert.deepEqual(JSON.parse(init.body), {
          repository_ids: [1],
          permissions,
        });
        issued++;
        return Response.json({
          token: file ? fileToken : token,
          permissions:
            file && wider ? { ...permissions, issues: "write" } : permissions,
          repositories: [{ id: wrongScope ? 2 : 1 }],
          expires_at: new Date(Date.now() + 3600000).toISOString(),
          repository_selection: "selected",
        });
      }
      if (url.includes("/contents/")) {
        assert.equal(
          url,
          "https://api.github.com/repos/studio/api/contents/db/app.sql?ref=" +
            sha,
        );
        assert.equal(auth, "Bearer " + fileToken);
        fileReads++;
        return new Response(migration);
      }
      if (url.includes("/studio/ui/")) assert.equal(auth, null);
      else assert.equal(auth, "Bearer " + token);
      if (offline) return new Response(null, { status: 503 });
      const pr = pull(url);
      pr.head.sha = sha;
      pr.state = state;
      return Response.json(pr);
    }
    const call = (body) =>
      reviews(
        web,
        team.id,
        actor,
        new Request(
          origin,
          body
            ? {
                method: "POST",
                headers: { origin, "content-type": "application/json" },
                body: JSON.stringify(body),
              }
            : {},
        ),
        origin,
        github,
      );
    const create = {
      action: "create",
      id,
      refs: ["studio/api#42", "studio/ui#88"],
    };
    const link = async () => {
      const res = await call(create);
      assert.equal(res.status, 201, "App-scoped creation");
      return (await res.json()).id;
    };
    const alive = async (key) =>
      (await pool.query("SELECT 1 FROM pga_reviews WHERE id=$1", [key]))
        .rowCount;
    const event = {
      action: "synchronize",
      installation: { id: 51 },
      repository: { id: 1, full_name: "Studio/API", owner: { id: 7 } },
      pull_request: { base: { repo: { id: 1 } }, number: 42 },
      number: 42,
    };
    async function send(data = event, delivery = randomUUID(), key = secret) {
      const body = JSON.stringify(data);
      return (
        await webhook(
          web,
          new Request(origin, {
            method: "POST",
            body,
            headers: {
              "x-github-delivery": delivery,
              "x-hub-signature-256": await sign(key, body),
              "x-github-event": "pull_request",
            },
          }),
          github,
        )
      ).status;
    }
    wrongScope = true;
    assert.equal((await call(create)).status, 503);
    wrongScope = false;
    wider = true;
    const pinned = {
      ...create,
      migration,
      migrationSource: "studio/api#42:db/app.sql",
    };
    assert.equal((await call(pinned)).status, 503);
    assert.equal(fileReads, 0);
    wider = false;
    const firstResponse = await call(pinned);
    assert.equal(firstResponse.status, 201);
    assert.equal(fileReads, 1);
    const first = (await firstResponse.json()).id;
    assert.equal((await call({ action: "open", id: first })).status, 200);
    const list = await (await call()).text();
    assert.ok(!list.includes("installation_id") && !list.includes(token));
    const before = issued;
    assert.equal(await send(event, randomUUID(), "different"), 401);
    assert.equal(await send({ ...event, installation: { id: 52 } }), 204);
    assert.equal(issued, before);
    const old = randomUUID();
    assert.equal(await send(event, old), 204);
    assert.equal(await alive(first), 1);
    sha = "b".repeat(40);
    const second = await link();
    const count = issued;
    assert.equal(await send(event, old), 204);
    assert.equal(issued, count);
    const delivery = randomUUID();
    offline = true;
    assert.equal(await send(event, delivery), 503);
    assert.equal(await alive(first), 1);
    offline = false;
    assert.deepEqual(
      await Promise.all([send(event, delivery), send(event, delivery)]),
      [204, 204],
    );
    assert.equal(await alive(first), 0);
    assert.equal(await alive(second), 1);
    assert.equal(
      (
        await pool.query(
          "SELECT 1 FROM pga_events WHERE action='review-stale' AND actor='github-app:51'",
        )
      ).rowCount,
      1,
    );
    state = "closed";
    assert.equal(await send({ ...event, action: "closed" }), 204);
    assert.equal(await alive(second), 0);
    state = "open";
    const expired = await link();
    const active = (await (await call(pinned)).json()).id;
    await pool.query("UPDATE pga_reviews SET expires=now() WHERE id=$1", [
      expired,
    ]);
    await pool.query(
      "UPDATE pga_review_deliveries SET received_at=now()-interval '8 days' WHERE delivery=$1",
      [old],
    );
    const sweep = async () => {
      await pool.query("SELECT graphile_worker.add_job('expireReviews')");
      worker("once");
    };
    process.env.PGARBOR_PROJECT_TEAMS = other.id;
    await sweep();
    assert.equal(await alive(expired), 1);
    process.env.PGARBOR_PROJECT_TEAMS = team.id;
    await sweep();
    assert.equal(await alive(expired), 0);
    assert.equal(await alive(active), 1);
    assert.equal(
      (await pool.query("SELECT 1 FROM pga_review_deliveries")).rowCount,
      2,
    );
    const scan = (apply = false, lookup = github) =>
      reconcileReviews(web, process.env, team.id, apply, lookup);
    // A review created before installing the App has a different policy.
    // It must survive the scan without using the new credentials.
    const beforeFreeze = issued;
    await assert.rejects(
      reconcileReviews(
        web,
        { ...process.env, PGARBOR_EXPORT_ONLY: "1" },
        team.id,
        true,
        github,
      ),
    );
    assert.equal(issued, beforeFreeze);
    const baseline = await scan();
    assert.deepEqual(baseline, {
      apply: false,
      reviews: 2,
      pulls: 2,
      stale: 0,
      unresolved: 1,
      retired: 0,
    });
    const initialReads = fileReads;
    sha = "e".repeat(40);
    const replacement = await link();
    const requests = issued;
    assert.deepEqual(await scan(), { ...baseline, reviews: 3, stale: 1 });
    assert.equal(issued, requests + 1);
    assert.equal(await alive(active), 1);
    await assert.rejects(
      reconcileReviews(web, process.env, other.id, true, github),
    );
    offline = true;
    assert.equal((await scan(true)).unresolved, 3);
    offline = false;
    state = "unknown";
    assert.equal(await send(), 503);
    assert.equal((await call({ action: "open", id: active })).status, 503);
    assert.equal((await scan(true)).unresolved, 3);
    assert.equal(await alive(active), 1);
    state = "open";
    let paused = false;
    await assert.rejects(
      scan(true, async (url, options) => {
        if (!paused) {
          windowMode("export-only");
          paused = true;
        }
        return github(url, options);
      }),
    );
    assert.ok(paused);
    await assert.rejects(scan(true));
    windowMode("active");
    assert.equal(await alive(active), 1);
    assert.equal((await scan(true)).retired, 1);
    assert.equal(await alive(active), 0);
    assert.equal(await alive(replacement), 1);
    assert.equal((await scan(true)).retired, 0);
    state = "closed";
    const concurrent = await Promise.all([scan(true), scan(true)]);
    assert.equal(concurrent[0].retired + concurrent[1].retired, 1);
    assert.equal(await alive(replacement), 0);
    assert.equal(fileReads, initialReads);
    assert.equal(
      (
        await pool.query(
          "SELECT FROM pga_events WHERE actor='review-reconciler' AND action='review-stale' AND team=$1",
          [team.id],
        )
      ).rowCount,
      2,
    );
    console.log(
      "Missed PR delivery, dry run, policy drift, ambiguous heads, pause race and atomic review retirement passed",
    );
    console.log(
      "App token scope, webhook retirement, redelivery and worker expiration passed",
    );
  } finally {
    for (const k of [...Object.keys(env), "PGARBOR_PROJECT_TEAMS"]) {
      if (saved[k] === undefined) delete process.env[k];
      else process.env[k] = saved[k];
    }
  }
}
