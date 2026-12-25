import assert from "node:assert/strict";
import { usage } from "../lib/usage.ts";

export async function checkUsage({ pool, actor, sam, id, clone, team, other }) {
  const db = await pool.connect();
  const original = process.env.PGARBOR_PROJECT_TEAMS;
  const report = (person = actor, period = "current") =>
    usage(db, person, period);
  try {
    await db.query("BEGIN");
    await db.query("SET LOCAL TIME ZONE 'America/Los_Angeles'");
    assert.equal(await report(sam), null);
    assert.equal(await report({ ...actor, organizationId: "another" }), null);
    assert.equal(await report(actor, "invalid"), null);
    const current = await report();
    assert.equal(current.lines.length, 2);
    assert.equal(current.organizationId, actor.organizationId);
    for (const line of current.lines) {
      assert.deepEqual(line.sqlDays, []);
      assert.equal(line.team, team.name);
      assert.equal(line.teamId, team.id);
      assert.ok(
        line.builtInPeriod &&
          Number.isInteger(line.buildMs) &&
          line.buildMs >= 0,
      );
      assert.equal(line.exports, line.project === clone.id ? 1 : 0);
      assert.equal(line.exportBytes, String(line.exports * line.bytes));
    }
    await db.query(
      `INSERT INTO pga_reviews(id,team,project,creator,pins,expires)
       SELECT gen_random_uuid(),$1,$2,$3,'[{}]'::jsonb,now()+delta
       FROM unnest(ARRAY[interval '1 hour',interval '-1 hour']) AS delta`,
      [team.id, id, actor.userId],
    );
    assert.equal(
      (await report()).capacity.previews,
      current.capacity.previews + 1,
    );
    process.env.PGARBOR_PROJECT_TEAMS = other.id;
    assert.equal((await report()).capacity.previews, 0);
    assert.deepEqual((await report()).lines, []);
    process.env.PGARBOR_PROJECT_TEAMS = original;
    const start = current.start;
    assert.match(start, /-01T00:00:00.000000Z$/);
    // An existing image contributes one hour to last month. Only the first
    // export belongs to last month. Identical later requests count separately.
    await db.query(
      `UPDATE pga_projects SET finished_at=$1::timestamptz - interval '1 hour',build_ms=NULL WHERE id=$2`,
      [start, id],
    );
    await db.query(
      `INSERT INTO pga_events(team,project,actor,action,at)
      SELECT $1,$2,$3,'export',$4::timestamptz + offset_seconds * interval '1 second'
      FROM unnest(ARRAY[-1,0,0]) AS offset_seconds`,
      [team.id, id, actor.userId, start],
    );
    // Three simultaneous admissions before midnight finish in the next month.
    // The fourth has no outcome. It must never look like a zero-time success.
    const starts = await db.query(
      `INSERT INTO pga_events(team,project,actor,action,at)
      SELECT $1,$2,$3,'query-started',$4::timestamptz + delta * interval '1 second'
      FROM unnest(ARRAY[-1,-1,-1,0]) AS delta RETURNING event_id,at`,
      [team.id, id, actor.userId, start],
    );
    await db.query(
      `INSERT INTO pga_events(team,project,actor,action,at,query_start,query_ms)
       VALUES ($1,$2,$3,'query-failed',$4,$5,80),($1,$2,$3,'query-finished',$4,$6,120),($1,$2,$3,'query-disconnected',$4,$7,33)`,
      [
        team.id,
        id,
        actor.userId,
        start,
        starts.rows[0].event_id,
        starts.rows[1].event_id,
        starts.rows[2].event_id,
      ],
    );
    const previous = await report(actor, "previous");
    assert.equal(previous.capacity, null);
    assert.equal(previous.end, start);
    assert.equal(previous.lines.length, 1);
    const line = previous.lines[0];
    assert.deepEqual(line.sqlDays, [
      {
        day: starts.rows[0].at.toISOString().slice(0, 10),
        runs: 3,
        disconnected: 1,
        disconnectedMs: "33",
        failed: 1,
        missing: 0,
        elapsedMs: "233",
        failedMs: "80",
      },
    ]);
    assert.equal(line.buildMs, null);
    assert.equal(line.builtInPeriod, true);
    assert.equal(line.byteSeconds, String(3600 * line.bytes));
    assert.equal(line.exports, 1);
    const retained = (await report()).lines.find((r) => r.project === id);
    assert.deepEqual(retained.sqlDays, [
      {
        day: start.slice(0, 10),
        runs: 1,
        disconnected: 0,
        disconnectedMs: "0",
        failed: 0,
        missing: 1,
        elapsedMs: "0",
        failedMs: "0",
      },
    ]);
    assert.deepEqual(
      (await report()).lines.find((r) => r.project === clone.id).sqlDays,
      [],
    );
    process.env.PGARBOR_PROJECT_TEAMS = other.id;
    assert.deepEqual((await report(actor, "previous")).lines, []);
    process.env.PGARBOR_PROJECT_TEAMS = original;
    assert.equal(retained.builtInPeriod, false);
    assert.equal(retained.exportBytes, String(2 * line.bytes));
    await db.query('UPDATE member SET role=$1 WHERE "userId"=$2', [
      "admin",
      actor.userId,
    ]);
    assert.equal(await report(), null);
  } finally {
    process.env.PGARBOR_PROJECT_TEAMS = original;
    await db.query("ROLLBACK");
    db.release();
  }
}
