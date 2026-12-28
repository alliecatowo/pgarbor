// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
const empty = (status) => new Response(null, { status });
const validText = (s, max) =>
  typeof s === "string" &&
  s.trim() !== "" &&
  s.length <= max &&
  s.isWellFormed() &&
  !s.includes("\0");
export async function savedQueries(request, db, owner) {
  const head = Number(request.headers.get("x-revision"));
  if (!Number.isSafeInteger(head) || head <= 0) return empty(400);
  const current = "SELECT 1 FROM workspace WHERE owner=? AND revision=?";
  if (request.method === "GET") {
    const [access, list] = await db.batch([
      db.prepare(current).bind(owner, head),
      db
        .prepare(
          "SELECT id,title,statement,version,updated FROM saved_query WHERE owner=? AND EXISTS(" +
            current +
            ") ORDER BY updated DESC,title",
        )
        .bind(owner, owner, head),
    ]);
    if (!access.results.length) return empty(409);
    return Response.json(
      { queries: list.results },
      { headers: { "cache-control": "private, no-store" } },
    );
  }
  if (request.method !== "POST") return empty(405);
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const body = await request.json().catch(() => null);
  const { action, id, version, title, statement } = body ?? {};
  if (!["create", "update", "delete"].includes(action)) return empty(400);
  if (
    action !== "create" &&
    (typeof id !== "string" ||
      !/^[a-f0-9-]{36}$/.test(id) ||
      !Number.isSafeInteger(version) ||
      version < 1)
  )
    return empty(400);
  if (
    action !== "delete" &&
    (!validText(title, 64) ||
      /[\p{Cc}\p{Cf}]/u.test(title) ||
      !validText(statement, 8192))
  )
    return empty(400);
  // Guard the project revision and the independent query version in the write.
  const result = await (
    action === "delete"
      ? db
          .prepare(
            "DELETE FROM saved_query WHERE owner=? AND id=? AND version=? AND EXISTS(" +
              current +
              ") RETURNING id",
          )
          .bind(owner, id, version, owner, head)
      : action === "update"
        ? db
            .prepare(
              "UPDATE OR IGNORE saved_query SET title=?,statement=?,updated=unixepoch(),version=version+1 WHERE owner=? AND id=? AND version=? AND EXISTS(" +
                current +
                ") RETURNING id",
            )
            .bind(title.trim(), statement, owner, id, version, owner, head)
        : db
            .prepare(
              `INSERT INTO saved_query(id,owner,title,statement)
        SELECT ?,owner,?,? FROM workspace WHERE owner=? AND revision=?
        AND (SELECT count(*) FROM saved_query WHERE owner=?)<20
        ON CONFLICT DO NOTHING RETURNING id`,
            )
            .bind(
              crypto.randomUUID(),
              title.trim(),
              statement,
              owner,
              head,
              owner,
            )
  ).first();
  return empty(result ? 204 : 409);
}
