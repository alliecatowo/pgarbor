// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { trends as aggregate } from "../lib/trends.ts";
import { activity } from "../lib/activity.ts";

export async function checkActivity({
  web,
  pool,
  actor,
  sam,
  team,
  other,
  id,
  clone,
  origin,
}) {
  const read = (
    query = "",
    scope = team.id,
    user = actor,
    settings = process.env,
  ) =>
    activity(
      web,
      scope,
      user,
      new Request(origin + "?" + query),
      origin,
      settings,
    );
  const list = async (...args) => {
    const response = await read(...args);
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("cache-control"), "private, no-store");
    return response.json();
  };
  for (const query of [
    "days=1",
    "days=7&category=exports",
    "days=14&days=30",
    "days=7&day=2026-11-11",
    "before=abc",
    "project=1",
    "category=toString",
    "day=2026-02-29",
    "run=-1",
    "day=2024-03-32",
    "run=1&run=2",
    "actor=worker",
  ])
    assert.equal((await read(query)).status, 400);
  assert.equal(
    (await read("", team.id, { ...actor, organizationId: "other" })).status,
    404,
  );
  assert.equal((await read("", team.id, actor, {})).status, 404);
  const failures = await list(
    "category=failures&project=" + clone.id,
    team.id,
    sam,
  );
  assert.equal(failures.events.length, 2);
  for (const entry of failures.events) {
    assert.equal(entry.action, "attempt-error");
    assert.equal(typeof entry.ms, "number");
    assert.deepEqual(Object.keys(entry).sort(), [
      "action",
      "at",
      "bytes",
      "failure",
      "generation",
      "id",
      "ms",
      "name",
      "project",
      "reconstructed",
      "run",
    ]);
  }
  const exports = await list("category=exports&project=" + id);
  const github = exports.events.find((e) => e.run);
  assert.ok(github.bytes > 0);
  const run = await list("run=" + github.run);
  assert.ok(
    run.events.length > 0 && run.events.every((e) => e.run === github.run),
  );
  const trends = await list("days=7", team.id, sam);
  assert.equal(trends.days.length, 7);
  assert.equal(trends.total.ready, 2);
  assert.equal(trends.total.failed, 0);
  assert.equal(trends.total.errors, 2);
  assert.equal(trends.total.attempts, 4);
  assert.ok(trends.total.reviews > 0);
  assert.ok(trends.total.exports >= exports.events.length);
  assert.equal(
    trends.days.reduce((n, d) => n + d.exports, 0),
    trends.total.exports,
  );
  const scoped = await list("days=14&project=" + clone.id);
  assert.equal(scoped.days.length, 14);
  assert.equal(scoped.total.ready, 1);
  assert.equal(scoped.total.attempts, 3);
  const measured = await pool.query(
    "SELECT max(attempt_ms) AS slowest FROM pga_events WHERE project=$1",
    [clone.id],
  );
  assert.equal(scoped.total.p95, measured.rows[0].slowest);
  const quiet = await list("days=30", other.id);
  assert.equal(quiet.days.length, 30);
  assert.ok(
    quiet.days.every((d) => d.p95 === null && d.ready === 0 && d.exports === 0),
  );
  assert.equal(quiet.total.p95, null);
  assert.equal(
    (await read("days=7", team.id, { ...actor, organizationId: "other" }))
      .status,
    404,
  );
  // Day p95s of 19 ms and 900 ms should produce a pooled p95 of 20 ms.
  const db = await pool.connect();
  try {
    await db.query("BEGIN");
    await db.query("SET LOCAL TIME ZONE 'Pacific/Auckland'");
    const {
      rows: [fixture],
    } = await db.query(
      "INSERT INTO pga_projects(id,team,name,creator,template) VALUES(gen_random_uuid(),$1,'Window test',$2,'blank') RETURNING id",
      [team.id, actor.userId],
    );
    await db.query(
      `INSERT INTO pga_events(team,project,actor,action,attempt_key,attempt_ms,at)
      SELECT $1,$2,'worker','attempt-built','991:'||i,
        CASE WHEN i=21 THEN 900 ELSE i END,
        date_trunc('day',now(),'UTC') - CASE WHEN i=22 THEN interval '145 hours'
          WHEN i=21 THEN interval '144 hours' ELSE interval '1 hour' END
      FROM generate_series(1,22) i`,
      [team.id, fixture.id],
    );
    const result = await aggregate(
      db,
      team.id,
      actor.organizationId,
      fixture.id,
      7,
    );
    assert.equal(result.total.attempts, 21);
    assert.equal(result.total.p95, 20);
    assert.equal(result.days[1].p95, 19);
    assert.equal(result.days[6].p95, 900);
    assert.equal(result.days[0].p95, null);
    console.log("Pooled attempt latency, UTC boundaries and empty days passed");
  } finally {
    await db.query("ROLLBACK");
    db.release();
  }
  const reviews = await list("category=reviews");
  assert.ok(reviews.events.some((e) => e.action === "review-stale"));
  // Repeat timestamps span multiple pages. Use a disposable day away from the current usage window.
  const { rows } = await pool.query(
    `INSERT INTO pga_events(team,project,actor,action,at)
    SELECT $1,$2,'worker','review-expired','2018-05-31 23:59:59.999999+00' FROM generate_series(1,43)
    RETURNING event_id`,
    [team.id, id],
  );
  const query = "day=2018-05-31&category=reviews";
  const first = await list(query);
  assert.equal(first.events.length, 20);
  const second = await list(query + "&before=" + first.next);
  const last = await list(query + "&before=" + second.next);
  assert.equal(last.next, null);
  assert.deepEqual(
    [...first.events, ...second.events, ...last.events].map((e) => e.id),
    rows
      .map((r) => r.event_id)
      .sort()
      .reverse(),
  );
  assert.equal((await list("day=2018-06-01")).events.length, 0);
  assert.equal((await list("before=" + first.next, other.id)).events.length, 0);
  console.log(
    "Activity filter validation, tied timestamps, UTC window and field projection passed",
  );
  return async () => {
    assert.equal((await read("before=" + first.next)).status, 404);
    assert.equal((await read("days=7")).status, 404);
  };
}
