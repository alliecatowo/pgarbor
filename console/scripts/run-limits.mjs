// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { limitHistory } from "../lib/limit-history.ts";
import { serverSql } from "../lib/server-sql.ts";

export async function runLimits({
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
}) {
  const prior = process.env.PGARBOR_COMPUTE_SOCKET;
  process.env.PGARBOR_COMPUTE_SOCKET = dir + "/unused.sock";
  const invoke = (method, body, project = id, person = actor) =>
    serverSql(
      web,
      team.id,
      person,
      new Request(origin + "?project=" + project, {
        method,
        headers: {
          origin,
          "content-type":
            method === "PUT" ? "application/json" : "text/plain;charset=UTF-8",
        },
        body,
      }),
      origin,
    );
  const put = (limit, revision, person) =>
    invoke("PUT", JSON.stringify({ limit, revision }), id, person);
  const read = async () =>
    (await (await invoke("GET", undefined, clone.id)).json()).monthly;
  try {
    assert.equal((await put(1, 0, sam)).status, 404);
    assert.equal(
      (await put(1, 0, { ...actor, organizationId: "other" })).status,
      404,
    );
    for (const limit of [0.25, -1, 22321, "0", false])
      assert.equal((await put(limit, 0)).status, 400);
    const changes = await Promise.all([put(0, 0), put(0, 0)]);
    assert.deepEqual(changes.map((r) => r.status).sort(), [204, 409]);
    assert.equal((await read()).limit, 0);
    assert.equal((await invoke("POST", "SELECT 1", clone.id)).status, 429);
    assert.equal((await read()).used, 0);
    windowMode("export-only");
    assert.equal((await put(null, 1)).status, 404);
    const download = await call(null, clone.id);
    windowMode("active");
    assert.equal(download.status, 200);
    await pool.query(
      `INSERT INTO pga_events(team,project,actor,action,at)
      SELECT $1,$2,'limit-test','query-started',
        (date_trunc('month',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC') + delta
      FROM unnest(ARRAY[interval '-1 microsecond', interval '0']) AS delta`,
      [team.id, id],
    );
    const month = await read();
    assert.equal(month.used, 1);
    assert.match(month.reset, /-01T00:00:00.000Z$/);
    assert.equal((await put(1, 1)).status, 204);
    assert.equal((await invoke("POST", "SELECT 1", clone.id)).status, 429);
    assert.equal((await put(null, 2)).status, 204);
    assert.equal((await put(null, 3)).status, 204);
    assert.deepEqual(
      (
        await pool.query(
          "SELECT actor,monthly FROM pga_run_limits WHERE organization=$1 AND team=$2 ORDER BY revision",
          [actor.organizationId, team.id],
        )
      ).rows,
      [0, 1, null].map((monthly) => ({ actor: actor.userId, monthly })),
    );
    const history = (through, person = actor, settings = process.env) =>
      limitHistory(
        web,
        team.id,
        person,
        new Request(origin + "?through=" + through),
        origin,
        settings,
      );
    for (const cursor of ["0", "-1", "2147483648", "1e2", "4.5"])
      assert.equal((await history(cursor)).status, 404);
    assert.equal((await history(3, sam)).status, 404);
    assert.equal(
      (await history(3, { ...actor, organizationId: "wrong" })).status,
      404,
    );
    assert.equal((await history(3, actor, {})).status, 404);
    const original = await history(3);
    assert.match(original.headers.get("cache-control"), /no-store/);
    const revisions = await original.json();
    assert.deepEqual(
      revisions.map((r) => [r.actor, r.revision, r.before, r.after]),
      [
        [actor.userId, 3, 1, null],
        [actor.userId, 2, 0, 1],
        [actor.userId, 1, null, 0],
      ],
    );
    for (let i = 3; i < 14; i++)
      assert.equal((await put(i === 13 ? null : i, i)).status, 204);
    const latest = await (await history(14)).json();
    assert.equal(latest.length, 10);
    const older = await (await history(latest.at(-1).revision - 1)).json();
    assert.deepEqual(
      [...latest, ...older].map((r) => r.revision),
      Array.from({ length: 14 }, (_, i) => 14 - i),
    );
    assert.deepEqual(await (await history(3)).json(), revisions);
    console.log(
      "Owner-only run limit revision pages and pinned history passed",
    );
    console.log(
      "Team monthly caps, stale edits, UTC cutoff, export and permission checks passed",
    );
    return download;
  } finally {
    await pool.query(
      "DELETE FROM pga_events WHERE actor='limit-test' AND team=$1",
      [team.id],
    );
    if (prior === undefined) delete process.env.PGARBOR_COMPUTE_SOCKET;
    else process.env.PGARBOR_COMPUTE_SOCKET = prior;
  }
}
