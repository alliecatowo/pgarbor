// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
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
