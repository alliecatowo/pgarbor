// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { access, writeFile } from "node:fs/promises";
import { SignJWT, generateKeyPair } from "jose";
import {
  checkout,
  identity,
  revision,
} from "../../.github/actions/fixture/client.mjs";
import { setTimeout as delay } from "node:timers/promises";
import { projects } from "../lib/projects.ts";
import { ownerPause } from "../lib/owner-pause.ts";
import { fixture } from "../lib/fixtures.ts";

export async function checkFixture({
  windowMode,
  pool,
  team,
  actor,
  sam,
  other,
  id,
  clone,
  dir,
  run,
}) {
  const original = process.env.PGARBOR_CI_FIXTURES;
  const rule = {
    organization: actor.organizationId,
    team: team.id,
    project: id,
    repository: "alliecatowo/pgarbor",
    repository_owner_id: "98134425",
    repository_id: "1421069850",
    environment: "identity-test",
    workflow: "workload-identity.yml",
    event: "workflow_dispatch",
    sub: "repo:alliecatowo@98134425/pgarbor@1421069850:environment:identity-test",
  };
  const origin = "https://control.example.invalid";
  const url = origin + "/api/teams/" + team.id + "/fixtures/" + id;
  const { privateKey, publicKey } = await generateKeyPair("RS256");
  const keys = async () => publicKey;
  const claims = {
    repository: rule.repository,
    repository_id: rule.repository_id,
    repository_owner_id: rule.repository_owner_id,
    environment: rule.environment,
    sub: rule.sub,
    aud: url,
    iss: "https://token.actions.githubusercontent.com",
    ref: "refs/heads/main",
    workflow_ref:
      rule.repository +
      "/.github/workflows/workload-identity.yml@refs/heads/main",
    event_name: rule.event,
    run_id: "100",
    run_attempt: "1",
  };
  const sign = (changes = {}) =>
    new SignJWT({ ...claims, ...changes })
      .setIssuedAt()
      .setNotBefore("0s")
      .setExpirationTime("5m")
      .setJti(crypto.randomUUID())
      .setProtectedHeader({ alg: "RS256" })
      .sign(privateKey);
  const deliver = (endpoint, opts, verifier = keys) =>
    fixture(
      pool,
      team.id,
      endpoint.split("/").at(-1),
      new Request(endpoint, opts),
      origin,
      verifier,
    );
  const send = async (changes = {}, endpoint = url) =>
    deliver(endpoint, {
      method: "POST",
      headers: { authorization: "Bearer " + (await sign(changes)) },
    });
  process.env.PGARBOR_CI_FIXTURES = JSON.stringify([
    rule,
    { ...rule, project: clone.id },
  ]);
  const restore = () => {
    if (original === undefined) delete process.env.PGARBOR_CI_FIXTURES;
    else process.env.PGARBOR_CI_FIXTURES = original;
  };
  try {
    windowMode("export-only");
    assert.equal((await send()).status, 404);
    windowMode("active");
    for (const change of [
      { aud: origin },
      { aud: [url] },
      { repository_id: "2" },
      { repository_owner_id: "2" },
      { ref: "refs/heads/other" },
      { environment: "other" },
      { sub: "other" },
      { event_name: "pull_request" },
      { workflow_ref: "other" },
      { job_workflow_ref: "other" },
    ]) {
      assert.equal((await send(change)).status, 404);
    }
    const ownerDecision = async (mode, revision) =>
      ownerPause(
        pool,
        actor.organizationId,
        actor.userId,
        new Request(
          origin,
          mode
            ? {
                method: "PUT",
                headers: {
                  origin,
                  "x-pgarbor-mode": mode,
                  "x-pgarbor-revision": String(revision),
                },
              }
            : {},
        ),
        origin,
        false,
      );
    const latest =
      (await (await ownerDecision()).json()).changes[0]?.revision ?? 0;
    assert.equal((await ownerDecision("pause", latest)).status, 200);
    const heldToken = await sign({ run_attempt: "44" });
    const held = () =>
      deliver(url, {
        method: "POST",
        headers: { authorization: "Bearer " + heldToken },
      });
    assert.equal((await held()).status, 404);
    assert.equal((await ownerDecision("resume", latest + 1)).status, 200);
    assert.equal((await held()).status, 404);
    await delay(1100);
    console.log(
      "Organization pause denied fixtures and invalidated unused identities after resume",
    );
    const copied = url.replace(id, clone.id);
    assert.equal((await send({ aud: copied }, copied)).status, 404);
    const responses = await Promise.all([send(), send()]);
    assert.deepEqual(responses.map((r) => r.status).sort(), [200, 409]);
    const live = process.argv.includes("identity");
    const token = live ? identity : () => sign({ run_attempt: "2" });
    const sender = live
      ? (endpoint, opts) =>
          fixture(pool, team.id, id, new Request(endpoint, opts), origin)
      : deliver;
    const repository = { full_name: rule.repository };
    const pr = {
      event: "pull_request",
      conclusion: "success",
      head_sha: "a".repeat(40),
      repository,
      head_repository: repository,
    };
    assert.throws(() =>
      revision(
        "workflow_run",
        { workflow_run: { ...pr, head_repository: null } },
        rule.repository,
      ),
    );
    const sha = live
      ? revision(
          "workflow_dispatch",
          {},
          rule.repository,
          process.env.GITHUB_SHA,
        )
      : revision("workflow_run", { workflow_run: pr }, rule.repository);
    const { folder, database, branch } = await checkout(
      url,
      sha,
      dir,
      token,
      sender,
      process.env.PGARBOR_BIN,
    );
    run("exec", database, "-b", branch, "-c", "DELETE FROM varieties");
    const count = (name) =>
      run("exec", database, "-b", name, "-c", "SELECT count(*) FROM varieties")
        .statements[0].rows;
    assert.deepEqual(count(branch), [[0]]);
    assert.deepEqual(count("main"), [[3]]);
    execFileSync(process.execPath, ["../.github/actions/fixture/post.mjs"], {
      env: { RUNNER_TEMP: dir, STATE_folder: folder },
    });
    await assert.rejects(access(folder), { code: "ENOENT" });
    const change = (
      paused,
      revision,
      who = actor,
      project = id,
      scope = team.id,
      from = origin,
    ) =>
      projects(
        pool,
        scope,
        who,
        new Request(origin, {
          method: "POST",
          headers: { origin: from, "content-type": "application/json" },
          body: JSON.stringify({
            action: "fixture-access",
            id: project,
            paused,
            revision,
          }),
        }),
        origin,
      );
    const state = async (who = actor) =>
      (
        await (
          await projects(pool, team.id, who, new Request(origin), origin)
        ).json()
      ).projects.find((p) => p.id === id).ci;
    assert.equal(await state(sam), undefined);
    const current = await state();
    assert.equal(current.workflow.repository, rule.repository);
    assert.equal(current.workflow.sub, undefined);
    assert.equal(current.revision, 0);
    assert.equal((await change(true, 0, sam)).status, 403);
    assert.equal((await change(true, 0, actor, clone.id)).status, 404);
    assert.equal((await change(true, 0, actor, id, other.id)).status, 404);
    assert.equal(
      (await change(true, 0, actor, id, team.id, "https://else.invalid"))
        .status,
      403,
    );
    assert.equal((await change(true, -1)).status, 400);
    const old = await sign({ run_attempt: "33" });
    const prior = () =>
      deliver(url, {
        method: "POST",
        headers: { authorization: "Bearer " + old },
      });
    assert.deepEqual(
      (await Promise.all([change(true, 0), change(true, 0)]))
        .map((r) => r.status)
        .sort(),
      [200, 409],
    );
    assert.equal((await state()).paused, true);
    const manual = await projects(
      pool,
      team.id,
      actor,
      new Request(origin + "?download=" + id),
      origin,
    );
    assert.equal(manual.status, 200);
    const offline = join(dir, "ci-paused.pga");
    await writeFile(offline, new Uint8Array(await manual.arrayBuffer()));
    run("verify", offline);
    assert.equal((await prior()).status, 404);
    assert.equal((await send({ run_attempt: "4" })).status, 404);
    assert.equal((await change(false, 0)).status, 409);
    windowMode("export-only");
    assert.equal((await change(false, 1)).status, 409);
    windowMode("active");
    assert.equal((await change(false, 1)).status, 200);
    assert.equal((await state()).revision, 2);
    assert.equal((await prior()).status, 404);
    await delay(1100);
    // A fresh identity reaches the existing one-delivery-per-attempt check.
    assert.equal((await send()).status, 409);
    console.log(
      "CI access roles, stale changes, signed identities and fresh credentials after resume passed",
    );
    console.log(
      live
        ? "Real GitHub fixture identity verified"
        : "Signed fixture route, duplicate delivery, branch isolation and cleanup passed",
    );
  } finally {
    restore();
  }
  return async () => {
    process.env.PGARBOR_CI_FIXTURES = JSON.stringify([rule]);
    try {
      assert.equal((await send({ run_attempt: "3" })).status, 404);
    } finally {
      restore();
    }
  };
}
