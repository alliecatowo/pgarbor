// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { reviews } from "../lib/reviews.ts";
export function config(team, organization) {
  return JSON.stringify(
    ["studio/api", "studio/ui"].map((repository, i) => ({
      repository,
      repository_id: String(i + 1),
      repository_owner_id: "7",
      organization,
      team,
    })),
  );
}
export function pull(url) {
  const repo = url.includes("/api/")
    ? { id: 1, full_name: "studio/api" }
    : { id: 2, full_name: "studio/ui" };
  return {
    number: Number(url.split("/").pop()),
    state: "open",
    base: { repo: { ...repo, owner: { id: 7 } } },
    head: { repo, sha: "a".repeat(40) },
  };
}
export async function checkReviews({
  windowMode,
  web,
  pool,
  team,
  actor,
  sam,
  id,
  clone,
}) {
  const original = process.env.PGARBOR_REVIEW_REPOS;
  process.env.PGARBOR_REVIEW_REPOS = config(team.id, actor.organizationId);
  const origin = "https://test.local";
  let count = 0,
    mode = "";
  async function github(url, opts) {
    count++;
    assert.equal(opts.redirect, "error");
    const pr = pull(url);
    if (mode === "fork") pr.head.repo.id = 4;
    if (mode === "transfer") pr.base.repo.owner.id = 8;
    if (mode === "closed") pr.state = "closed";
    if (mode === "changed" && pr.number === 88) pr.head.sha = "b".repeat(40);
    if (mode === "offline") return new Response(null, { status: 503 });
    return Response.json(pr);
  }
  const call = (body, who = actor, from = origin) =>
    reviews(
      web,
      team.id,
      who,
      new Request(
        origin,
        body
          ? {
              method: "POST",
              headers: { origin: from, "content-type": "application/json" },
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
  windowMode("export-only");
  assert.equal((await call(create)).status, 404);
  assert.equal((await call()).status, 404);
  windowMode("active");
  assert.equal((await call(create, sam)).status, 404);
  assert.equal((await call(create, actor, "https://other.local")).status, 403);
  assert.equal((await call({ ...create, id: clone.id })).status, 404);
  assert.equal((await call({ ...create, refs: ["wrong/api#3"] })).status, 400);
  for (const migration of [1, " ", "\0", "é".repeat(16385)])
    assert.equal((await call({ ...create, migration })).status, 400);
  assert.equal(count, 0);
  for (mode of ["fork", "transfer", "closed"])
    assert.equal((await call(create)).status, 409);
  mode = "";
  const link = async () => {
    const r = await call(create);
    assert.equal(r.status, 201);
    return { action: "open", id: (await r.json()).id };
  };
  const migration = "-- café\r\nCREATE TABLE new_tickets(id int);";
  const attached = await call({ ...create, migration });
  assert.equal(attached.status, 201);
  const request = {
    id: (await attached.json()).id,
    action: "open",
    includeMigration: true,
  };
  const info = await (await call()).json();
  assert.equal(info.reviews[0].scriptBytes, Buffer.byteLength(migration));
  assert.ok(!JSON.stringify(info).includes("new_tickets"));
  assert.equal((await call(request, sam)).status, 404);
  const bundle = await (await call(request)).formData();
  assert.equal(await bundle.get("migration").text(), migration);
  assert.deepEqual(
    Buffer.from(await bundle.get("snapshot").arrayBuffer()),
    (await pool.query("SELECT image FROM pga_projects WHERE id=$1", [id]))
      .rows[0].image,
  );
  assert.equal((await call({ ...request, action: "retire" })).status, 204);
  assert.equal((await call(request)).status, 404);
  const open = await link();
  assert.equal((await (await call()).json()).reviews[0].pins.length, 2);
  assert.equal((await call(open, sam)).status, 404);
  assert.equal(
    (await call(open, { ...actor, organizationId: "different" })).status,
    404,
  );
  mode = "offline";
  assert.equal((await call(open)).status, 503);
  mode = "";
  const role = (who, role) =>
    pool.query(
      'UPDATE member SET role=$1 WHERE "userId"=$2 AND "organizationId"=$3',
      [role, who.userId, who.organizationId],
    );
  await role(sam, "admin");
  await role(actor, "member");
  assert.equal((await call(open, sam)).status, 404);
  await role(actor, "owner");
  const result = await call(open, sam);
  await role(sam, "member");
  assert.equal(result.status, 200);
  assert.deepEqual(
    Buffer.from(await result.arrayBuffer()),
    (await pool.query("SELECT image FROM pga_projects WHERE id=$1", [id]))
      .rows[0].image,
  );
  mode = "changed";
  assert.equal((await call(open)).status, 410);
  mode = "";
  assert.equal((await call(open)).status, 404);
  const second = await link();
  mode = "closed";
  assert.equal((await call(second)).status, 410);
  mode = "";
  const third = await link();
  assert.equal((await call({ ...third, action: "retire" })).status, 204);
  assert.equal((await call(third)).status, 404);
  const batch = await Promise.all(
    Array.from({ length: 6 }, () => call(create)),
  );
  assert.deepEqual(
    batch.map((r) => r.status).sort(),
    [201, 201, 201, 201, 201, 409],
  );
  await pool.query("UPDATE pga_reviews SET expires=now() WHERE team=$1", [
    team.id,
  ]);
  assert.equal((await (await call()).json()).reviews.length, 0);
  const expired = await batch.find((r) => r.ok).json();
  assert.equal((await call({ ...expired, action: "open" })).status, 404);
  await link();
  if (original === undefined) delete process.env.PGARBOR_REVIEW_REPOS;
  else process.env.PGARBOR_REVIEW_REPOS = original;
  console.log("Multi-repository reviews passed");
}
