// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { randomBytes, createHash } from "node:crypto";
const digest = (code) => createHash("sha256").update(code).digest("hex");
const empty = (status) => new Response(null, { status });
const json = async (request) =>
  request.headers.get("content-type") === "application/json"
    ? request.json().catch(() => null)
    : null;

export async function manageRecovery(request, env, auth, session) {
  const owner = session.user.id;
  const body = await json(request);
  if (
    !["create", "revoke"].includes(body?.action) ||
    typeof body?.password !== "string" ||
    !body.password ||
    body.password.length > 128
  )
    return empty(400);
  if (!(await env.LINKS.limit({ key: owner })).success) return empty(429);
  // Bind the write to both the session and the credential that we verified.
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
  const guard = `EXISTS(SELECT 1 FROM account a JOIN session s ON s.userId=a.userId
 WHERE a.userId=? AND a.providerId='credential' AND a.password=? AND s.id=?)`;
  const args = [owner, account.password, session.session.id];
  if (body.action === "revoke") {
    const revoked = await env.DB.prepare(
      "DELETE FROM account_recovery WHERE owner=? AND " + guard,
    )
      .bind(owner, ...args)
      .run();
    return empty(revoked.meta.changes ? 204 : 409);
  }
  const code = "pgar_" + randomBytes(32).toString("hex");
  const issued = await env.DB.prepare(
    `INSERT INTO account_recovery(owner,digest,expires)
 SELECT ?,?,unixepoch()+15552000 WHERE ${guard}
 ON CONFLICT(owner) DO UPDATE SET digest=excluded.digest,expires=excluded.expires RETURNING expires`,
  )
    .bind(owner, digest(code), ...args)
    .first();
  if (!issued) return empty(409);
  return Response.json(
    { code, expires: issued.expires },
    { headers: { "cache-control": "no-store" } },
  );
}

export async function resetPassword(request, env, auth, headers, ip) {
  if (request.method !== "POST" || new URL(request.url).search)
    return empty(400);
  if (!(await env.LINKS.limit({ key: "recover:" + ip })).success)
    return empty(429);
  if (await auth.api.getSession({ headers })) return empty(409);
  const body = await json(request);
  const { username, code, newPassword } = body ?? {};
  if (
    typeof username !== "string" ||
    !/^([a-z][a-z0-9_-]{2,31}|gh\.[1-9][0-9]{0,15})$/.test(username) ||
    typeof code !== "string" ||
    !/^pgar_[0-9a-f]{64}$/.test(code) ||
    typeof newPassword !== "string" ||
    newPassword.length < 15 ||
    newPassword.length > 128 ||
    newPassword === code
  )
    return empty(400);
  const proof = digest(code);
  const row = await env.DB.prepare(
    `SELECT r.owner FROM account_recovery r JOIN user u ON u.id=r.owner
 WHERE r.digest=? AND r.expires>unixepoch() AND u.name=? AND u.email=?`,
  )
    .bind(proof, username, username + "@users.pgarbor.invalid")
    .first();
  if (!row) return empty(400);
  const password = await (await auth.$context).password.hash(newPassword);
  // Recheck after hashing. D1 batches are transactional. The password trigger
  // consumes the code and only the winning salted hash can revoke sessions.
  const [changed] = await env.DB.batch([
    env.DB.prepare(
      `UPDATE account SET password=?,updatedAt=? WHERE userId=? AND providerId='credential'
    AND EXISTS(SELECT 1 FROM account_recovery WHERE owner=? AND digest=? AND expires>unixepoch()) RETURNING id`,
    ).bind(password, new Date().toISOString(), row.owner, row.owner, proof),
    env.DB.prepare(
      `DELETE FROM session WHERE userId=? AND EXISTS(
    SELECT 1 FROM account WHERE userId=? AND providerId='credential' AND password=?)`,
    ).bind(row.owner, row.owner, password),
  ]);
  return empty(changed.results.length === 1 ? 204 : 400);
}
