// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
const empty = (status) => new Response(null, { status });
export const sweep = async (db) => {
  await db.prepare("DELETE FROM preview_plan WHERE expires<=unixepoch()").run();
  return db
    .prepare(
      "DELETE FROM cloud_preview WHERE id IN (SELECT id FROM cloud_preview WHERE expires<=unixepoch() ORDER BY expires LIMIT 100)",
    )
    .run();
};

// Copy inside D1 so the revision check, cap and snapshot are atomic.
// A repeated PR event must preserve the reviewer's edits and original deadline.
export async function createPreview(
  db,
  owner,
  revision,
  name,
  connection = null,
  historical = null,
) {
  if (
    historical !== null &&
    (connection !== null || !Number.isSafeInteger(historical) || historical < 1)
  )
    return empty(400);
  const [, created] = await db.batch([
    expired(db, owner),
    historical !== null
      ? db
          .prepare(
            `INSERT INTO cloud_preview(id,owner,name,source_revision,image,expires)
       SELECT ?,w.owner,?,h.revision,h.image,unixepoch()+86400
       FROM workspace w JOIN workspace_history h ON h.owner=w.owner
       WHERE w.owner=? AND w.revision=? AND h.revision=?
       AND (SELECT count(*) FROM cloud_preview WHERE owner=w.owner)<2
       ON CONFLICT DO NOTHING RETURNING id`,
          )
          .bind(crypto.randomUUID(), name, owner, revision, historical)
      : db
          .prepare(
            `INSERT INTO cloud_preview(id,owner,connection,name,source_revision,image,expires)
 SELECT ?,w.owner,?,?,w.revision,w.image,min(unixepoch()+86400,coalesce(g.expires,unixepoch()+86400))
 FROM workspace w LEFT JOIN enabled_repository g ON g.owner=w.owner AND g.id=? AND g.previews=1 AND g.expires>unixepoch()
 WHERE w.owner=? AND w.revision=? AND (? IS NULL OR g.id IS NOT NULL)
 AND (SELECT count(*) FROM cloud_preview WHERE owner=w.owner)<2
 ON CONFLICT DO NOTHING RETURNING id`,
          )
          .bind(
            crypto.randomUUID(),
            connection,
            name,
            connection,
            owner,
            revision,
            connection,
          ),
  ]);
  const row =
    created.results[0] ??
    (connection
      ? await db
          .prepare(
            "SELECT id FROM live_preview WHERE owner=? AND connection=? AND name=? AND connection IN (SELECT id FROM enabled_repository)",
          )
          .bind(owner, connection, name)
          .first()
      : null);
  return row ? Response.json({ id: row.id }) : empty(409);
}
export async function previews(request, env, owner, history = false) {
  if (history && request.method !== "POST") return empty(405);
  const db = env.DB;
  if (request.method === "GET") {
    const id = new URL(request.url).searchParams.get("id");
    if (id !== null) {
      const row = await db
        .prepare(
          "SELECT image FROM live_preview WHERE owner=? AND id=? AND revision=?",
        )
        .bind(owner, id, Number(request.headers.get("x-revision")))
        .first();
      return row
        ? new Response(new Uint8Array(row.image), {
            headers: { "content-type": "application/octet-stream" },
          })
        : empty(404);
    }
    const { results } = await db
      .prepare(
        `SELECT id,name,repository,source_revision,revision,length(image) bytes,expires,receipt,
        (SELECT g.id FROM github_access g WHERE g.id=live_preview.connection AND g.preview_checks=1) check_connection,
        (SELECT count(*) FROM preview_sql_key k WHERE k.preview=live_preview.id AND k.expires>unixepoch()) token_count
        FROM live_preview WHERE owner=? ORDER BY expires,id`,
      )
      .bind(owner)
      .all();
    return Response.json({
      previews: results.map((row) => ({
        ...row,
        receipt: row.receipt ? JSON.parse(row.receipt) : null,
      })),
    });
  }
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const body = await request.json().catch(() => null);
  if (request.method === "DELETE" && typeof body?.id === "string") {
    const r = await db
      .prepare(
        "DELETE FROM cloud_preview WHERE owner=? AND id=? AND revision=?",
      )
      .bind(owner, body.id, Number(request.headers.get("x-revision")))
      .run();
    return empty(r.meta.changes ? 204 : 409);
  }
  const revision = Number(request.headers.get("x-revision"));
  if (
    request.method !== "POST" ||
    !Number.isSafeInteger(revision) ||
    revision < 1 ||
    (history
      ? !Number.isSafeInteger(body?.source) || body.source < 1
      : body?.source !== undefined) ||
    !validName(body?.name)
  )
    return empty(400);
  if (!(await env.LINKS.limit({ key: "preview:" + owner })).success)
    return empty(429);
  return createPreview(
    db,
    owner,
    revision,
    body.name,
    null,
    history ? body.source : null,
  );
}

const expired = (db, owner) =>
  db
    .prepare("DELETE FROM cloud_preview WHERE owner=? AND expires<=unixepoch()")
    .bind(owner);
const validName = (name) =>
  typeof name === "string" &&
  /^[a-zA-Z0-9][a-zA-Z0-9_-]{0,39}$/.test(name) &&
  !/^pr-/i.test(name);

export async function backupPreview(request, env, owner) {
  if (request.method !== "PUT") return empty(405);
  if (request.headers.get("content-type") !== "application/octet-stream")
    return empty(415);
  const name = request.headers.get("x-project-name");
  const revision = Number(request.headers.get("x-revision"));
  if (!validName(name) || !Number.isSafeInteger(revision) || revision < 1)
    return empty(400);
  if (!(await env.LINKS.limit({ key: "preview:" + owner })).success)
    return empty(429);
  if (Number(request.headers.get("content-length")) > 1048576)
    return empty(413);
  const image = await request.arrayBuffer();
  if (image.byteLength > 1048576) return empty(413);
  // Either superblock can survive. The engine validates the database on open.
  const magic = new TextEncoder().encode("PGARBOR\0");
  const bytes = new Uint8Array(image);
  if (
    bytes.length < 8192 ||
    ![0, 4096].some((offset) => magic.every((b, i) => bytes[offset + i] === b))
  )
    return empty(400);
  const db = env.DB;
  // Zero denotes an external backup. Workspace revisions always start at one.
  const [, created] = await db.batch([
    expired(db, owner),
    db
      .prepare(
        `INSERT INTO cloud_preview(id,owner,name,source_revision,image,expires)
    SELECT ?,owner,?,0,?,unixepoch()+86400 FROM workspace
    WHERE owner=? AND revision=? AND (SELECT count(*) FROM cloud_preview WHERE owner=?)<2
    ON CONFLICT DO NOTHING RETURNING id,name,source_revision,revision,expires,length(image) AS bytes`,
      )
      .bind(crypto.randomUUID(), name, image, owner, revision, owner),
  ]);
  const preview = created.results[0];
  return preview ? Response.json({ preview }) : empty(409);
}
