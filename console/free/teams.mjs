// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { confirmPassword, uuid as validId } from "./github.mjs";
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
export async function teams(
  request,
  env,
  actor,
  auth,
  workplace,
  sessionId,
  providers = new Map(),
) {
  const sql = (query, ...args) => env.DB.prepare(query).bind(...args);
  if (request.method === "GET") {
    const [org, groups, members, checkpoint, reviews] = await env.DB.batch([
      sql(
        "SELECT o.id,o.name,s.id AS ssoRule FROM cloud_org o LEFT JOIN team_sso s ON s.org=o.id WHERE o.owner=?",
        actor,
      ),
      sql(
        "SELECT t.id,t.name FROM cloud_team t JOIN cloud_org o ON o.id=t.org WHERE o.owner=? ORDER BY t.name",
        actor,
      ),
      sql(
        `SELECT m.id,m.accepted,EXISTS(SELECT 1 FROM workplace WHERE principal=m.recipient AND org=o.id) workProfile,t.id team,t.name teamName,o.name orgName,
     u.name owner,r.name recipient,o.owner=? manager,w.name project,w.revision,
     CASE WHEN o.owner=? THEN min(m.id) OVER (PARTITION BY o.id,m.recipient) END person,
     CASE WHEN w.owner IS NOT NULL THEN m.expires END expires,
     e.id editor,e.expires editorExpires,live.name liveName,live.revision liveRevision
     ${joins} ${visible}
     LEFT JOIN active_editor e ON e.member=m.id
     LEFT JOIN workspace live ON live.owner=e.owner
     WHERE o.owner=? OR m.recipient=? ORDER BY o.name,t.name,r.name`,
        actor,
        actor,
        actor,
        actor,
      ),
      sql("SELECT id,created FROM editor_checkpoint WHERE owner=?", actor),
      sql(
        `SELECT r.id,r.member,r.preview,r.revision,r.name,r.expires,r.decision,r.note,r.reviewed,r.team,r.reviewer,
        CASE WHEN g.share_receipt=1 THEN p.receipt END AS receipt FROM active_review r
        JOIN preview_review g ON g.id=r.id JOIN cloud_preview p ON p.id=r.preview
        WHERE r.owner=? OR r.recipient=? ORDER BY r.name,r.team,r.reviewer`,
        actor,
        actor,
      ),
    ]);
    return Response.json({
      checkpoint: checkpoint.results[0] ?? null,
      org: org.results[0]
        ? {
            ...org.results[0],
            ssoConfigured: [...providers.values()].some(
              (p) => p.org === org.results[0].id,
            ),
          }
        : null,
      teams: groups.results,
      members: members.results,
      reviews: reviews.results.map((row) => ({
        ...row,
        receipt: row.receipt ? JSON.parse(row.receipt) : null,
      })),
    });
  }
  if (request.method !== "POST") return empty(405);
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const body = await request.json().catch(() => null);
  if (!body || typeof body !== "object") return empty(400);
  const { name, target, code, revision, password, minutes } = body;
  // Separate verbs keep an older gateway from silently issuing a 24-hour grant.
  const timed = body.action === "share-timed" || body.action === "edit-timed";
  if (timed ? ![15, 60, 240, 1440].includes(minutes) : minutes !== undefined)
    return empty(400);
  const lifetime = timed ? minutes * 60 : 86400;
  const action = timed ? body.action.slice(0, -6) : body.action;
  if (
    workplace &&
    !["code", "accept", "remove", "download", "decision"].includes(action)
  )
    return empty(403);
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
  if (action === "restore-checkpoint" || action === "keep-changes") {
    if (
      !Number.isSafeInteger(revision) ||
      revision <= 0 ||
      !Number.isSafeInteger(body.checkpoint)
    )
      return empty(400);
    const command =
      action === "restore-checkpoint"
        ? "UPDATE editor_checkpoint SET restore=1"
        : "DELETE FROM editor_checkpoint";
    return change(
      sql(
        command +
          " WHERE owner=? AND id=? AND EXISTS(SELECT 1 FROM workspace WHERE owner=? AND revision=?)",
        actor,
        body.checkpoint,
        actor,
        revision,
      ),
    );
  }
  if (!id(target)) return empty(400);
  if (action === "require-sso" || action === "allow-personal") {
    const enable = action === "require-sso";
    if (!sessionId || (enable ? body.rule !== undefined : !validId(body.rule)))
      return empty(400);
    if (!(await env.LINKS.limit({ key: actor })).success) return empty(429);
    if (!(await confirmPassword(request, auth, password))) return empty(403);
    const owned =
      "SELECT o.id FROM cloud_org o JOIN session s ON s.userId=o.owner WHERE o.id=? AND o.owner=? AND s.id=?";
    return change(
      enable
        ? sql(
            `INSERT INTO team_sso(id,org) SELECT ?,id FROM (${owned}) WHERE true ON CONFLICT DO NOTHING`,
            uuid(),
            target,
            actor,
            sessionId,
          )
        : sql(
            `DELETE FROM team_sso WHERE id=? AND org IN (${owned})`,
            body.rule,
            target,
            actor,
            sessionId,
          ),
    );
  }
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
     AND NOT EXISTS(SELECT 1 FROM workplace WHERE principal=c.recipient AND org<>o.id)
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
  // Resolve a current membership, never a display name or browser-supplied user ID.
  // Both the anchor and every deleted row must belong to the acting owner.
  if (action === "remove-person")
    return change(
      sql(
        `DELETE FROM team_member WHERE ${managed} AND recipient=(
        SELECT recipient FROM team_member WHERE id=? AND ${managed}
      )`,
        actor,
        target,
        actor,
      ),
    );
  if (action === "remove")
    return change(
      sql(
        `DELETE FROM team_member WHERE id=? AND (recipient=? OR ${managed})`,
        target,
        actor,
        actor,
      ),
    );
  if (action === "end-review")
    return change(
      sql(
        "DELETE FROM preview_review WHERE id=? AND preview IN (SELECT id FROM cloud_preview WHERE owner=?)",
        target,
        actor,
      ),
    );
  if (action === "decision") {
    const { decision, note } = body;
    if (
      !["approved", "changes"].includes(decision) ||
      typeof note !== "string" ||
      note.length > 500 ||
      note.includes("\u0000") ||
      (decision === "changes" && !note.trim())
    )
      return empty(400);
    return change(
      sql(
        `UPDATE preview_review SET decision=?, note=?, reviewed=unixepoch()
    WHERE id=? AND recipient=? AND EXISTS(SELECT 1 FROM active_review WHERE id=preview_review.id)`,
        decision,
        note.trim(),
        target,
        actor,
      ),
    );
  }
  if (action === "end-edit")
    return change(
      sql("DELETE FROM cloud_editor WHERE id=? AND owner=?", target, actor),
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
  if (action === "share" || action === "edit" || action === "review") {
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
    if (action === "review") {
      if (!id(body.preview)) return empty(400);
      return change(
        sql(
          `INSERT INTO preview_review(id,member,preview,recipient,revision,share_receipt)
      SELECT ?,m.id,p.id,m.recipient,p.revision,? ${joins} JOIN live_preview p ON p.owner=o.owner
      WHERE o.owner=? AND m.id=? AND m.accepted=1 AND p.id=? AND p.revision=?
      ON CONFLICT DO NOTHING`,
          uuid(),
          Number(body.shareReceipt === true),
          actor,
          target,
          body.preview,
          revision,
        ),
      );
    }
    if (action === "edit")
      return change(
        sql(
          `INSERT INTO cloud_editor(id,member,owner,recipient,expires)
        SELECT ?,m.id,o.owner,m.recipient,unixepoch()+? ${joins}
        JOIN workspace w ON w.owner=o.owner
        WHERE o.owner=? AND m.id=? AND m.accepted=1 AND w.revision=?
          AND NOT EXISTS (SELECT 1 FROM team_member other JOIN cloud_team g ON g.id=other.team
            WHERE g.org=o.id AND other.recipient=m.recipient AND other.expires>unixepoch() AND other.revision=w.revision)
        ON CONFLICT(owner,recipient) DO UPDATE SET id=excluded.id,member=excluded.member,expires=excluded.expires
        WHERE cloud_editor.expires<=unixepoch()`,
          uuid(),
          lifetime,
          actor,
          target,
          revision,
        ),
      );
    return change(
      sql(
        `UPDATE team_member SET revision=?,expires=unixepoch()+? WHERE id=? AND accepted=1 AND ${managed}
     AND EXISTS(SELECT 1 FROM workspace WHERE owner=? AND revision=?)
     AND NOT EXISTS(SELECT 1 FROM active_editor e WHERE e.owner=? AND e.recipient=team_member.recipient)`,
        revision,
        lifetime,
        target,
        actor,
        actor,
        revision,
        actor,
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
