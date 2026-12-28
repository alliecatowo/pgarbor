// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { Encrypter } from "age-encryption";
import {
  confirmPassword,
  validRepository,
  uuid,
  verifyJob,
} from "./github.mjs";
const empty = (status) => new Response(null, { status });

export async function manageBackup(request, db, owner, auth) {
  if (request.method === "GET") {
    const backup = await db
      .prepare(
        "SELECT id,repository,recipient,expires,attempted,exported,revision,run_id,unixepoch() AS checked FROM github_backup WHERE owner=?",
      )
      .bind(owner)
      .first();
    return Response.json({ backup: backup ?? null });
  }
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const body = await request.json().catch(() => null);
  if (request.method === "DELETE" && uuid(body?.id)) {
    const removed = await db
      .prepare("DELETE FROM github_backup WHERE owner=? AND id=?")
      .bind(owner, body.id)
      .run();
    return empty(removed.meta.changes ? 204 : 409);
  }
  const head = Number(request.headers.get("x-revision"));
  if (
    request.method !== "POST" ||
    !validRepository(body) ||
    !Number.isSafeInteger(head) ||
    head < 1 ||
    typeof body.recipient !== "string" ||
    !body.recipient.startsWith("age1") ||
    body.recipient.length > 3000 ||
    body.recipient.startsWith("age1tag")
  )
    return empty(400);
  try {
    new Encrypter().addRecipient(body.recipient);
  } catch {
    return empty(400);
  }
  if (!(await confirmPassword(request, auth, body.password))) return empty(403);
  const result = await db
    .prepare(
      `INSERT INTO github_backup(owner,id,repository,repository_id,repository_owner_id,recipient)
 SELECT owner,?,?,?,?,? FROM workspace WHERE owner=? AND revision=? ON CONFLICT DO NOTHING RETURNING id`,
    )
    .bind(
      crypto.randomUUID(),
      body.repository,
      body.repository_id,
      body.repository_owner_id,
      body.recipient,
      owner,
      head,
    )
    .first();
  return empty(result ? 204 : 409);
}

export async function exportBackup(request, env) {
  const bearer = request.headers.get("authorization");
  if (
    request.method !== "POST" ||
    request.headers.has("cookie") ||
    request.headers.has("origin") ||
    !bearer?.startsWith("Bearer ") ||
    bearer.length > 16384 ||
    request.headers.get("content-type") !== "application/json"
  )
    return empty(403);
  const input = await request.json().catch(() => null);
  if (!uuid(input?.connection) || Object.keys(input).length !== 1)
    return empty(400);
  const db = env.DB;
  const rule = await db
    .prepare("SELECT * FROM github_backup WHERE id=? AND expires>unixepoch()")
    .bind(input.connection)
    .first();
  if (!rule) return empty(403);
  const proof = await verifyJob(bearer.slice(7), rule, env.ORIGIN, undefined, {
    backup: true,
  });
  if (!proof) return empty(403);
  // The atomic cooldown outlasts the maximum 600-second token lifetime.
  const claimed = await db
    .prepare(
      "UPDATE github_backup SET attempted=unixepoch() WHERE id=? AND expires>unixepoch() AND (attempted IS NULL OR attempted<=unixepoch()-900) RETURNING attempted",
    )
    .bind(rule.id)
    .first();
  if (!claimed) return empty(429);
  const row = await db
    .prepare(
      "SELECT image,revision FROM workspace WHERE owner=? AND EXISTS(SELECT 1 FROM github_backup WHERE id=? AND owner=workspace.owner)",
    )
    .bind(rule.owner, rule.id)
    .first();
  if (!row) return empty(409);
  const writer = new Encrypter();
  writer.addRecipient(rule.recipient);
  const bytes = await writer.encrypt(new Uint8Array(row.image));
  const accepted = await db
    .prepare(
      "UPDATE github_backup SET exported=unixepoch(),revision=?,run_id=? WHERE id=? AND attempted=? AND expires>unixepoch() RETURNING id",
    )
    .bind(row.revision, proof.run, rule.id, claimed.attempted)
    .first();
  if (!accepted) return empty(409);
  return new Response(bytes, {
    headers: {
      "content-type": "application/octet-stream",
      "x-revision": String(row.revision),
      "cache-control": "no-store",
    },
  });
}
