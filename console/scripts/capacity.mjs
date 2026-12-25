// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { projects } from "../lib/projects.ts";

export function capacity(migration, org, slots) {
  return execFileSync(
    process.execPath,
    ["scripts/control.mjs", "capacity", org, String(slots)],
    {
      encoding: "utf8",
      stdio: "pipe",
      timeout: 60000,
      env: { PATH: process.env.PATH, PGARBOR_MIGRATION_URL: migration },
    },
  );
}
export async function checkSlots({ web, actor, sam, team, other, migration }) {
  const origin = "https://localhost";
  const call = (id, method, user = actor, from = origin, settings = {}) =>
    projects(
      web,
      id,
      user,
      new Request(origin, {
        method,
        headers: { origin: from, "content-type": "application/json" },
      }),
      origin,
      settings,
    );
  const org = actor.organizationId;
  assert.equal((await call(team.id, "PUT")).status, 404);
  assert.throws(
    () => capacity(migration, org, 6),
    (e) => e.status === 1 && e.stderr.includes("0-5"),
  );
  assert.match(capacity(migration, org, 1), /0 \/ 1/);
  assert.equal((await call(team.id, "PUT", sam)).status, 404);
  assert.equal(
    (await call(team.id, "PUT", { ...actor, organizationId: "unrelated" }))
      .status,
    404,
  );
  assert.equal(
    (await call(team.id, "PUT", actor, "https://other.example")).status,
    404,
  );
  assert.equal(
    (
      await call(team.id, "PUT", actor, origin, {
        PGARBOR_PROJECT_TEAMS: team.id,
      })
    ).status,
    404,
  );
  const ids = [team.id, other.id];
  const responses = await Promise.all(ids.map((id) => call(id, "PUT")));
  assert.deepEqual(responses.map((r) => r.status).sort(), [200, 409]);
  const winner = ids[responses.findIndex((r) => r.ok)];
  const loser = ids.find((id) => id !== winner);
  assert.equal((await call(winner, "PUT")).status, 200);
  assert.equal((await call(loser, "PUT")).status, 409);
  assert.throws(
    () => capacity(migration, org, 0),
    (e) => e.status === 1 && e.stderr.includes("Release empty"),
  );
  assert.equal((await call(winner, "DELETE")).status, 200);
  assert.equal((await call(loser, "PUT")).status, 200);
  assert.equal((await call(loser, "DELETE")).status, 200);
  assert.match(capacity(migration, org, 0), /0 \/ 0/);
  assert.equal((await call(team.id, "PUT")).status, 409);
  console.log(
    "Owner project activation, one-slot race, idempotence, reassignment and capacity floor passed",
  );
}
