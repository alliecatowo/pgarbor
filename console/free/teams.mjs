// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
const empty = (status) => new Response(null, { status });
const joins = `FROM team_member m JOIN cloud_team t ON m.team=t.id
 JOIN cloud_org o ON o.id=t.org JOIN user u ON u.id=o.owner
 JOIN user r ON r.id=m.recipient`;
const visible = `LEFT JOIN workspace w ON w.owner=o.owner AND m.accepted=1
 AND m.revision=w.revision AND m.expires>unixepoch()`;
const id = (value) =>
  typeof value === "string" && /^[0-9a-f-]{36}$/.test(value);
const label = (value) =>
  typeof value === "string" && /^[A-Za-z0-9][A-Za-z0-9 ._-]{0,39}$/.test(value);
export async function teams(request, env, actor, auth) {
  const sql = (query, ...args) => env.DB.prepare(query).bind(...args);
  if (request.method === "GET") {
    const [org, groups, members] = await env.DB.batch([
      sql("SELECT id,name FROM cloud_org WHERE owner=?", actor),
      sql(
        "SELECT t.id,t.name FROM cloud_team t JOIN cloud_org o ON o.id=t.org WHERE o.owner=? ORDER BY t.name",
        actor,
      ),
      sql(
        `SELECT m.id,m.accepted,t.id team,t.name teamName,o.name orgName,
     u.name owner,r.name recipient,o.owner=? manager,w.name project,w.revision,
     CASE WHEN w.owner IS NOT NULL THEN m.expires END expires
     ${joins} ${visible} WHERE o.owner=? OR m.recipient=? ORDER BY o.name,t.name,r.name`,
        actor,
        actor,
        actor,
      ),
    ]);
    return Response.json({
      org: org.results[0] ?? null,
      teams: groups.results,
      members: members.results,
    });
  }
  if (request.method !== "POST") return empty(405);
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const body = await request.json().catch(() => null);
  if (!body || typeof body !== "object") return empty(400);
  const { action, name, target, code, revision, password } = body;
  const uuid = () => crypto.randomUUID();
  const change = async (statement) =>
    empty((await statement.run()).meta.changes ? 204 : 409);
  if (action === "code") {
    const key = uuid();
    await sql(
      `INSERT INTO invite_code(recipient,code) VALUES(?,?) ON CONFLICT(recipient)
     DO UPDATE SET code=excluded.code,expires=excluded.expires`,
      actor,
      key,
    ).run();
    return Response.json({ code: key });
  }
  if (action === "organization" && label(name))
    return change(
      sql(
        "INSERT INTO cloud_org(id,owner,name) VALUES(?,?,?) ON CONFLICT DO NOTHING",
        uuid(),
        actor,
        name,
      ),
    );
  if (!id(target)) return empty(400);
  if (action === "team" && label(name))
    return change(
      sql(
        `INSERT INTO cloud_team(id,org,name) SELECT ?,id,? FROM cloud_org WHERE id=? AND owner=?
      AND (SELECT count(*) FROM cloud_team WHERE org=?)<5 ON CONFLICT DO NOTHING`,
        uuid(),
        name,
        target,
        actor,
        target,
      ),
    );
  if (action === "invite" && id(code))
    return change(
      sql(
        `INSERT INTO team_member(id,team,recipient) SELECT ?,t.id,c.recipient
     FROM cloud_team t JOIN cloud_org o ON t.org=o.id JOIN invite_code c ON c.code=?
     WHERE o.owner=? AND t.id=? AND c.expires>unixepoch() AND c.recipient<>o.owner
     AND (SELECT count(*) FROM team_member WHERE team=t.id)<10 ON CONFLICT DO NOTHING`,
        uuid(),
        code,
        actor,
        target,
      ),
    );
  if (action === "accept")
    return change(
      sql(
        "UPDATE team_member SET accepted=1 WHERE id=? AND recipient=? AND accepted=0",
        target,
        actor,
      ),
    );
  const managed =
    "team IN (SELECT t.id FROM cloud_team t JOIN cloud_org o ON o.id=t.org WHERE o.owner=?)";
  if (action === "remove")
    return change(
      sql(
        `DELETE FROM team_member WHERE id=? AND (recipient=? OR ${managed})`,
        target,
        actor,
        actor,
      ),
    );
  if (action === "revoke")
    return change(
      sql(
        `UPDATE team_member SET revision=NULL,expires=NULL WHERE id=? AND ${managed}`,
        target,
        actor,
      ),
    );
  if (action === "delete-team")
    return change(
      sql(
        "DELETE FROM cloud_team WHERE id=? AND org IN (SELECT id FROM cloud_org WHERE owner=?)",
        target,
        actor,
      ),
    );
  if (action === "delete-org")
    return change(
      sql("DELETE FROM cloud_org WHERE id=? AND owner=?", target, actor),
    );
  if (!Number.isSafeInteger(revision) || revision <= 0) return empty(400);
  if (action === "share") {
    if (typeof password !== "string" || !password || password.length > 128)
      return empty(400);
    if (!(await env.LINKS.limit({ key: actor })).success) return empty(429);
    try {
      if (
        !(
          await auth.api.verifyPassword({
            headers: request.headers,
            body: { password },
          })
        ).status
      )
        return empty(403);
    } catch {
      return empty(403);
    }
    return change(
      sql(
        `UPDATE team_member SET revision=?,expires=unixepoch()+86400 WHERE id=? AND accepted=1 AND ${managed}
     AND EXISTS(SELECT 1 FROM workspace WHERE owner=? AND revision=?)`,
        revision,
        target,
        actor,
        actor,
        revision,
      ),
    );
  }
  const available = `${joins} ${visible} WHERE m.id=? AND m.recipient=? AND w.revision=?`;
  if (action === "copy")
    return change(
      sql(
        `INSERT INTO workspace(owner,name,revision,image) SELECT ?,w.name,?,w.image ${available}
     ON CONFLICT(owner) DO NOTHING`,
        actor,
        crypto.getRandomValues(new Uint32Array(1))[0] + 1,
        target,
        actor,
        revision,
      ),
    );
  if (action === "download") {
    const row = await sql(
      `SELECT w.image ${available}`,
      target,
      actor,
      revision,
    ).first();
    if (!row) return empty(404);
    return new Response(new Uint8Array(row.image), {
      headers: { "content-type": "application/octet-stream" },
    });
  }
  return empty(400);
}
