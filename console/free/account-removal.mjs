// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";

// Ordered identities catch same-size replacements. Keep the snapshot local to
// this request and compare it again inside the cascading delete.
const state = `json_object(
  'owner',u.id,
  'project',(SELECT json_object('name',name,'revision',revision) FROM workspace WHERE owner=u.id),
  'history',(SELECT json_group_array(revision ORDER BY revision) FROM workspace_history WHERE owner=u.id),
  'checkpoint',(SELECT id FROM editor_checkpoint WHERE owner=u.id),
  'queries',(SELECT json_group_array(json_array(id,version) ORDER BY id) FROM saved_query WHERE owner=u.id),
  'previews',(SELECT json_group_array(json_array(id,revision) ORDER BY id) FROM cloud_preview WHERE owner=u.id),
  'organization',(SELECT json_object('id',id,'name',name) FROM cloud_org WHERE owner=u.id),
  'teams',(SELECT json_group_array(t.id ORDER BY t.id) FROM cloud_team t JOIN cloud_org o ON t.org=o.id WHERE o.owner=u.id),
  'members',(SELECT json_group_array(json_array(m.id,m.recipient,m.accepted) ORDER BY m.id) FROM team_member m JOIN cloud_team t ON m.team=t.id JOIN cloud_org o ON t.org=o.id WHERE o.owner=u.id),
  'profiles',(SELECT json_group_array(w.principal ORDER BY w.principal) FROM workplace w JOIN cloud_org o ON w.org=o.id WHERE o.owner=u.id),
  'memberships',(SELECT json_group_array(json_array(id,accepted) ORDER BY id) FROM team_member WHERE recipient=u.id)
)`;
const empty = (status) => new Response(null, { status });
export async function accountRemoval(request, env, auth, session, headers) {
  const owner = session.user.id;
  const reviewing = request.method === "GET";
  if (!reviewing && request.method !== "POST") return empty(405);
  if (session.user.name.startsWith("work.")) return empty(403);
  if (headers.get("x-workspace-owner") !== owner) return empty(409);
  const row = await env.DB.prepare(
    `SELECT ${state} AS snapshot FROM user u WHERE u.id=?`,
  )
    .bind(owner)
    .first();
  if (!row) return empty(409);
  const guard = createHash("sha256").update(row.snapshot).digest("hex");
  if (reviewing) {
    const s = JSON.parse(row.snapshot);
    return Response.json(
      {
        guard,
        project: s.project,
        history: s.history.length,
        checkpoint: s.checkpoint !== null,
        queries: s.queries.length,
        previews: s.previews.length,
        organization: s.organization?.name ?? null,
        teams: s.teams.length,
        members: s.members.length,
        profiles: s.profiles.length,
        memberships: s.memberships.length,
      },
      { headers: { "cache-control": "private, no-store" } },
    );
  }
  if (headers.get("content-type")?.split(";")[0] !== "application/json")
    return empty(415);
  const text = await request.text();
  if (text.length > 32768) return empty(413);
  let body;
  try {
    body = JSON.parse(text);
  } catch {
    return empty(400);
  }
  if (body?.guard !== guard) return empty(409);
  if (
    typeof body.password !== "string" ||
    !body.password.length ||
    body.password.length > 128
  )
    return empty(400);
  if (!(await env.LINKS.limit({ key: owner })).success) return empty(429);
  const account = await env.DB.prepare(
    "SELECT password FROM account WHERE userId=? AND providerId='credential'",
  )
    .bind(owner)
    .first();
  if (
    !account?.password ||
    !(await (
      await auth.$context
    ).password.verify({ hash: account.password, password: body.password }))
  )
    return empty(403);
  // All sign-in methods and sessions reference user with ON DELETE CASCADE.
  const result = await env.DB.prepare(
    `DELETE FROM user AS u WHERE u.id=? AND
   EXISTS(SELECT 1 FROM account WHERE userId=u.id AND providerId='credential' AND password=?) AND
   EXISTS(SELECT 1 FROM session WHERE userId=u.id AND id=? AND unixepoch(expiresAt)>unixepoch()) AND
   ${state}=?`,
  )
    .bind(owner, account.password, session.session.id, row.snapshot)
    .run();
  if (!result.meta.changes) return empty(409);
  const out = new Headers({ "cache-control": "no-store" });
  // Sessions have already been removed. Expiring the browser cookie is best
  // effort and cannot change the outcome of the committed deletion.
  try {
    const signedOut = await auth.api.signOut({ headers, asResponse: true });
    for (const cookie of signedOut.headers.getSetCookie())
      out.append("set-cookie", cookie);
  } catch {
    console.warn("pgarbor:deleted-account:cookie-clear-failed");
  }
  return Response.json({ success: true }, { headers: out });
}
