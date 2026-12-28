// Run the real Better Auth schema and a restartable worker against disposable Postgres.
import assert from "node:assert/strict";
import { execFileSync as exec } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { Pool } from "pg";
import { betterAuth } from "better-auth";
import { setup } from "./runtime-roles.mjs";
import { canRegister } from "../lib/admission.ts";
import { directory } from "../lib/directory.mjs";
import { ownerPause } from "../lib/owner-pause.ts";
import { projects } from "../lib/projects.ts";
import { checkFixture } from "./fixtures.mjs";
import { checkGitHubApp } from "./github-app.mjs";
import { checkReviews } from "./reviews.mjs";
import { checkAttempts, checkLedger } from "./ledger-check.mjs";
import { checkActivity } from "./activity-check.mjs";
import { checkSlots } from "./capacity.mjs";
import { limitHistory } from "../lib/limit-history.ts";
import { checkRunnerOutcomes } from "./runner-outcomes.mjs";
import { runLimits } from "./run-limits.mjs";
import { checkUsage } from "./usage.mjs";
import { usage } from "../lib/usage.ts";
import { tasks } from "../worker/provision.mjs";

const origin = "http://localhost:3000";
const dir = await mkdtemp(join(tmpdir(), "pgarbor-check-"));
const password = randomBytes(32).toString("hex");
const docker = (...args) =>
  exec("docker", args, {
    encoding: "utf8",
    env: { ...process.env, POSTGRES_PASSWORD: password },
  }).trim();
let pool, web, container, network;
try {
  const image =
    "postgres@sha256:ee424c089b6914364967a22e5a14775073126c4ac9e6b4b2e377d48dfea46f4f";
  container = docker(
    "run",
    "--rm",
    "-d",
    "-e",
    "POSTGRES_PASSWORD",
    "-p",
    "127.0.0.1::5432",
    image,
  );
  const port = docker("port", container, "5432/tcp").split(":")[1];
  const connectionString =
    "postgres://postgres:" + password + "@127.0.0.1:" + port + "/postgres";
  pool = new Pool({ connectionString });
  for (let i = 0; i < 60; i++) {
    try {
      await pool.query("SELECT 1");
      break;
    } catch {
      await delay(500);
    }
  }
  const urls = await setup(pool, port);
  web = new Pool({ connectionString: urls.pgarbor_web });
  const opts = {
    database: web,
    secret: randomBytes(32).toString("hex"),
    baseURL: origin,
    emailAndPassword: { enabled: true },
    rateLimit: { enabled: true, storage: "database" },
    plugins: [directory()],
  };

  if (process.argv.includes("image")) {
    network = docker(
      "network",
      "create",
      "--internal",
      "pgarbor-" + randomBytes(8).toString("hex"),
    );
    docker("network", "connect", "--alias", "directory", network, container);
  }
  const worker = (command) => {
    if (network) {
      return exec(
        "docker",
        [
          "run",
          "--rm",
          "--platform",
          "linux/amd64",
          "--network",
          network,
          "--cap-drop=ALL",
          "--security-opt=no-new-privileges",
          "--read-only",
          "--tmpfs",
          "/tmp:rw,noexec,nosuid,nodev,size=32m,mode=1777",
          "--memory",
          "512m",
          "--pids-limit",
          "96",
          "--cpus",
          "1",
          "-e",
          "DATABASE_URL",
          "-e",
          "PGARBOR_PROJECT_TEAMS",
          "-e",
          "PGARBOR_REVIEW_CLEANUP",
          "pgarbor-worker:check",
          command,
        ],
        {
          env: {
            ...process.env,
            DATABASE_URL: urls.pgarbor_worker.replace(
              "127.0.0.1:" + port,
              "directory:5432",
            ),
          },
          timeout: 90000,
          stdio: ["ignore", "inherit", "inherit"],
        },
      );
    }
    return exec(process.execPath, ["worker/start.mjs", command], {
      env: {
        PATH: process.env.PATH,
        HOME: dir,
        DATABASE_URL: urls.pgarbor_worker,
        PGARBOR_PROJECT_TEAMS: process.env.PGARBOR_PROJECT_TEAMS,
        PGARBOR_REVIEW_CLEANUP: process.env.PGARBOR_REVIEW_CLEANUP,
        PGARBOR_BIN: process.env.PGARBOR_BIN,
      },
      timeout: 60000,
      stdio: ["ignore", "inherit", "inherit"],
    });
  };
  const { api } = betterAuth(opts);
  const name = "Maple";
  const res = await api.signUpEmail({
    body: {
      name,
      email: "owner@example.org",
      password: randomBytes(20).toString("hex"),
    },
    asResponse: true,
  });
  const headers = new Headers({
    cookie: res.headers
      .getSetCookie()
      .map((c) => c.split(";")[0])
      .join("; "),
  });
  const userId = (await res.json()).user.id;
  const { id: organizationId } = await api.createOrganization({
    body: { name, slug: "maple" },
    headers,
  });
  const team = await api.createTeam({
    body: { name: "Platform", organizationId },
    headers,
  });
  const other = await api.createTeam({
    body: { name: "Research", organizationId },
    headers,
  });
  const recipient = { email: "pending@example.org", emailVerified: true };
  const invitation = await api.createInvitation({
    headers,
    body: { organizationId, email: recipient.email, role: "member" },
  });
  const admitted = (person) => canRegister(new Set(), person, web);
  assert.equal(await admitted(recipient), true);
  assert.equal(await admitted({ ...recipient, emailVerified: false }), false);
  assert.equal(
    await admitted({ ...recipient, email: "else@example.org" }),
    false,
  );
  await pool.query(
    'UPDATE invitation SET "expiresAt" = CURRENT_TIMESTAMP WHERE id = $1',
    [invitation.id],
  );
  assert.equal(await admitted(recipient), false);
  await pool.query("DELETE FROM invitation WHERE id = $1", [invitation.id]);
  console.log("Verified recipient and invitation expiry passed");
  const actor = { userId, organizationId };
  const call = (data, id, scope = team.id) =>
    projects(
      web,
      scope,
      actor,
      new Request(
        origin + (id ? "?download=" + id : ""),
        data
          ? {
              method: "POST",
              headers: { origin, "content-type": "application/json" },
              body: JSON.stringify(data),
            }
          : {},
      ),
      origin,
    );
  const list = async () => (await (await call()).json()).projects;
  const enroll = async (teamId) =>
    api.addTeamMember({ headers, body: { organizationId, teamId, userId } });
  assert.equal((await call()).status, 404);
  process.env.PGARBOR_PROJECT_TEAMS = team.id;
  assert.equal((await call()).status, 404);
  await enroll(team.id);
  await enroll(other.id);
  assert.equal((await call(null, null, other.id)).status, 404);
  process.env.PGARBOR_PROJECT_TEAMS = team.id + " " + other.id;
  assert.equal((await call(null, null, other.id)).status, 200);
  const regular = await api.signUpEmail({
    body: {
      name: "Sam",
      email: "sam@example.org",
      password: randomBytes(20).toString("hex"),
    },
  });
  const sam = { userId: regular.user.id, organizationId };
  await api.addMember({ body: { ...sam, role: "member" } });
  await api.addTeamMember({ headers, body: { ...sam, teamId: team.id } });
  await checkSlots({
    web,
    actor,
    sam,
    team,
    other,
    migration: urls.pgarbor_owner,
  });
  assert.deepEqual(
    (
      await pool.query(
        "SELECT action FROM pga_capacity_events WHERE organization=$1 ORDER BY id",
        [organizationId],
      )
    ).rows.map((r) => r.action),
    ["capacity", "enabled", "released", "enabled", "released", "capacity"],
  );
  const windowMode = (mode) =>
    exec(
      process.execPath,
      ["scripts/control.mjs", "organization", organizationId, mode],
      {
        env: {
          PATH: process.env.PATH,
          PGARBOR_MIGRATION_URL: urls.pgarbor_owner,
        },
        encoding: "utf8",
        stdio: "pipe",
      },
    );
  const decide = (mode, revision, who = actor, from = origin, stack = false) =>
    ownerPause(
      web,
      who.organizationId,
      who.userId,
      new Request(origin, {
        method: "PUT",
        headers: {
          origin: from,
          "x-pgarbor-mode": mode,
          "x-pgarbor-revision": String(revision),
        },
      }),
      origin,
      stack,
    );
  assert.equal((await decide("pause", 0, sam)).status, 404);
  assert.equal(
    (await decide("pause", 0, { ...actor, organizationId: "other" })).status,
    404,
  );
  assert.equal(
    (await decide("pause", 0, actor, "https://other.example")).status,
    403,
  );
  assert.equal((await decide("pause", 0, actor, origin, true)).status, 409);
  assert.equal((await decide("pause", -1)).status, 400);
  const concurrent = await Promise.all([
    decide("pause", 0),
    decide("pause", 0),
  ]);
  assert.deepEqual(concurrent.map((r) => r.status).sort(), [200, 409]);
  assert.equal(
    (await call({ name: "Blocked", template: "blank" }, null, other.id)).status,
    409,
  );
  assert.equal((await decide("resume", 0)).status, 409);
  assert.match(windowMode("status"), /access export-only \(owner\)/);
  assert.match(
    windowMode("export-only"),
    /access export-only \(owner and operator\)/,
  );
  assert.equal((await decide("resume", 1)).status, 409);
  assert.match(windowMode("active"), /access export-only \(owner\)/);
  assert.equal((await (await call()).json()).exportOnly, true);
  const resumed = await decide("resume", 1);
  assert.equal(resumed.status, 200);
  assert.match(windowMode("status"), /access active/);
  assert.deepEqual(
    (await resumed.json()).changes.map((c) => [c.revision, c.paused, c.mine]),
    [
      [2, false, true],
      [1, true, true],
    ],
  );
  console.log(
    "Owner pause, conflicting writes, operator precedence and cross-team enforcement passed",
  );
  const item = { name: "Harvest", template: "orchard" };
  const pending = await call(item);
  assert.equal(pending.status, 202);
  const { id } = await pending.json();
  assert.equal((await call(item)).status, 409);
  assert.equal((await call(null, id)).status, 404);
  assert.match(windowMode("export-only"), /access export-only \(operator\)/);
  assert.match(windowMode("export-only"), /access export-only \(operator\)/);
  assert.equal(
    (await call({ name: "Blocked", template: "blank" }, null, other.id)).status,
    409,
  );
  // Previously admitted work can finish.
  worker("once");
  assert.equal((await list())[0].status, "ready");
  assert.match(windowMode("active"), /access active/);
  assert.deepEqual(
    (
      await pool.query(
        "SELECT mode FROM pga_access_events WHERE organization=$1 ORDER BY id",
        [organizationId],
      )
    ).rows.map((row) => row.mode),
    ["export-only", "active", "export-only", "active"],
  );
  const operator = await pool.connect();
  try {
    await operator.query("BEGIN");
    await operator.query(
      "SELECT FROM public.organization WHERE id=$1 FOR UPDATE",
      [organizationId],
    );
    await operator.query(
      "INSERT INTO public.pga_export_windows(organization) VALUES ($1)",
      [organizationId],
    );
    const waiting = call({ name: "Racing", template: "blank" });
    let blocked = false;
    for (let i = 0; i < 100; i++) {
      const state = await operator.query(
        "SELECT FROM pg_locks WHERE NOT granted AND locktype='transactionid' AND transactionid=pg_current_xact_id()::xid",
      );
      if (state.rowCount) {
        blocked = true;
        break;
      }
      await delay(20);
    }
    await operator.query("COMMIT");
    assert.equal((await waiting).status, 409);
    assert.ok(blocked);
  } finally {
    operator.release(true);
  }
  windowMode("active");
  console.log(
    "Organization access history, queued work and admission race passed",
  );
  assert.equal((await list())[0].status, "ready");
  await tasks(pool).provision({ id }, {});
  assert.equal(
    (await pool.query("SELECT * FROM pga_events WHERE action='ready'"))
      .rowCount,
    1,
  );
  assert.equal((await call(null, id, other.id)).status, 404);
  assert.equal(
    (await projects(web, team.id, sam, new Request(origin), origin)).status,
    200,
  );
  assert.equal(
    (
      await projects(
        web,
        team.id,
        sam,
        new Request(origin + "?download=" + id),
        origin,
      )
    ).status,
    403,
  );
  const post = (user, from, details = item) =>
    projects(
      web,
      team.id,
      user,
      new Request(origin, {
        method: "POST",
        headers: { origin: from, "content-type": "application/json" },
        body: JSON.stringify(details),
      }),
      origin,
    );
  assert.equal((await post(sam, origin)).status, 403);
  assert.equal((await post(actor, "https://other.example.org")).status, 403);
  assert.equal(
    (await post({ ...actor, organizationId: "other" }, origin)).status,
    404,
  );
  const copy = { name: "Review", template: "copy", source: id };
  assert.equal((await call(copy, null, other.id)).status, 404);
  const clone = await (await call(copy)).json();
  await checkAttempts(urls.pgarbor_worker, clone.id);
  worker("once");
  const download = await runLimits({
    pool,
    web,
    origin,
    team,
    actor,
    sam,
    id,
    clone,
    dir,
    call,
    windowMode,
  });
  assert.equal(download.status, 200);
  const path = join(dir, "restored.pga");
  await writeFile(path, new Uint8Array(await download.arrayBuffer()));
  const run = (...args) =>
    JSON.parse(
      exec(process.env.PGARBOR_BIN || "pgarbor", ["--json", ...args], {
        encoding: "utf8",
      }),
    );
  run("verify", path);
  assert.deepEqual(
    run("exec", path, "-c", "SELECT sum(stock) FROM varieties").statements[0]
      .rows,
    [[269]],
  );
  await checkUsage({ pool, actor, sam, id, clone, team, other });
  const checkRevocation = await checkFixture({
    sam,
    other,
    windowMode,
    pool: web,
    team,
    actor,
    id,
    clone,
    dir,
    run,
  });
  const { events } = await (await call()).json();
  assert.equal(events.filter((e) => e.github_run).length, 2);
  assert.ok(events.every((e) => !("actor" in e)));
  await checkReviews({ web, pool, team, actor, sam, id, clone, windowMode });
  await checkGitHubApp({
    web,
    pool,
    team,
    other,
    actor,
    id,
    worker,
    windowMode,
  });
  const revokedActivity = await checkActivity({
    web,
    pool,
    actor,
    sam,
    team,
    other,
    id,
    clone,
    origin,
  });
  const pendingResults = await Promise.all(
    [1, 2, 3, 4].map((n) => call({ name: "Test " + n, template: "blank" })),
  );
  assert.deepEqual(
    pendingResults.map((r) => r.status).sort(),
    [202, 202, 202, 409],
  );
  await api.removeTeamMember({
    headers,
    body: { organizationId, teamId: team.id, userId },
  });
  assert.equal((await call(null, id)).status, 404);
  assert.equal(
    (
      await limitHistory(
        web,
        team.id,
        actor,
        new Request(origin + "?through=14"),
        origin,
      )
    ).status,
    404,
  );
  await checkRevocation();
  await revokedActivity();
  assert.deepEqual((await usage(pool, actor, "current")).lines, []);
  worker("once");
  assert.equal(
    (
      await pool.query(
        "SELECT * FROM pga_projects WHERE status='failed' AND image IS NULL",
      )
    ).rowCount,
    3,
  );
  await checkLedger(pool, organizationId, urls, id);
  if (process.argv.includes("monitor")) {
    const { checkMonitoring } = await import("./monitor.mjs");
    await checkMonitoring({
      pool,
      container,
      port,
      docker,
      call,
      other,
      worker,
    });
  }
  if (process.argv.includes("recovery")) {
    const { drill } = await import("./recovery-check.mjs");
    await drill({ dir, image, port, password, pool, run });
  }
  const retryId = (
    await pool.query(
      "SELECT id FROM pga_projects WHERE team=$1 AND status='failed' LIMIT 1",
      [team.id],
    )
  ).rows[0].id;
  const retry = { action: "retry", id: retryId, generation: 0 };
  assert.equal((await call(retry)).status, 404);
  await enroll(team.id);
  assert.equal((await call(retry, null, other.id)).status, 409);
  assert.equal((await call({ ...retry, id })).status, 409);
  assert.equal((await call({ ...retry, generation: 2 })).status, 400);
  assert.equal((await post(sam, origin, retry)).status, 403);
  const race = await Promise.all([call(retry), call(retry)]);
  assert.deepEqual(race.map((r) => r.status).sort(), [202, 409]);
  const state = async () => (await list()).find((p) => p.id === retryId);
  assert.equal((await state()).generation, 1);
  await tasks(pool).provision(
    { id: retryId },
    { job: { id: "100000", attempts: 1, max_attempts: 3 } },
  );
  assert.equal((await state()).status, "queued");
  const revoke = () =>
    api.removeTeamMember({
      headers,
      body: { organizationId, teamId: team.id, userId },
    });
  await revoke();
  worker("once");
  await enroll(team.id);
  assert.equal((await state()).status, "failed");
  assert.equal((await call(retry)).status, 409);
  assert.equal((await call({ ...retry, generation: 1 })).status, 202);
  worker("once");
  assert.equal((await state()).status, "ready");
  // A full migration replay must preserve multiple terminal outcomes for one ID.
  exec(process.execPath, ["scripts/control.mjs", "apply"], {
    env: { PATH: process.env.PATH, PGARBOR_MIGRATION_URL: urls.pgarbor_owner },
    timeout: 90000,
  });
  assert.equal((await state()).generation, 2);
  assert.equal((await list()).length, 5);
  assert.deepEqual(
    (
      await pool.query(
        "SELECT action,generation FROM pga_events WHERE project=$1 AND action IN ('retry','ready','failed') ORDER BY generation,action='retry' DESC",
        [retryId],
      )
    ).rows,
    [
      { action: "failed", generation: 0 },
      { action: "retry", generation: 1 },
      { action: "failed", generation: 1 },
      { action: "retry", generation: 2 },
      { action: "ready", generation: 2 },
    ],
  );
  await checkRunnerOutcomes({
    web,
    team: team.id,
    actor,
    project: retryId,
    origin,
    dir,
  });
  await revoke();
  console.log(
    "Full quota, concurrent retry, stale delivery, revocation and generation history passed",
  );
  if (process.argv.includes("browser")) {
    await pool.query("CREATE DATABASE forest OWNER pgarbor_owner");
    exec(process.execPath, ["scripts/control.mjs", "apply"], {
      env: {
        PATH: process.env.PATH,
        PGARBOR_MIGRATION_URL: urls.pgarbor_owner.replace(
          /\/postgres$/,
          "/forest",
        ),
      },
      stdio: "inherit",
    });
    const { check } = await import("./pilot-local.mjs");
    await check({
      opts,
      dir,
      connectionString: urls.pgarbor_web,
      migration: urls.pgarbor_owner,
      admin: pool,
      userId,
      organizationId,
      team: other,
      worker,
    });
  }
  console.log(
    "Provision, restart, copy, CLI export, quota, membership and revocation passed",
  );
} catch (error) {
  // Next installs an uncaught exception handler. Preserve CI failure even
  // when that handler logs the error and lets the process finish normally.
  process.exitCode = 1;
  throw error;
} finally {
  try {
    await web?.end();
    await pool?.end();
  } finally {
    if (container) docker("stop", container);
    if (network) docker("network", "rm", network);
    await rm(dir, { recursive: true, force: true });
  }
}
