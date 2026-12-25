// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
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
  return async () =>
    assert.equal((await read("before=" + first.next)).status, 404);
}
