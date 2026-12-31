// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { validQuery, validLibrary } from "../lib/query-library.mjs";

const empty = (status) => new Response(null, { status });

// Use one statement so concurrent changes cannot split a restore. At most
// 20 rows use 60 bound values plus the owner, revision and incoming count.
async function restore(db, owner, head, queries) {
  if (!validLibrary(queries)) return empty(400);
  const values = queries.map(() => "(?,?,?)").join(",");
  const { meta } = await db
    .prepare(
      `WITH incoming(id,title,statement) AS (VALUES ${values}),
  destination AS MATERIALIZED (
    SELECT owner FROM workspace WHERE owner=? AND revision=?
      AND (SELECT count(*) FROM saved_query WHERE owner=workspace.owner)+? <= 20
      AND NOT EXISTS(SELECT 1 FROM saved_query q JOIN incoming i ON q.title=i.title WHERE q.owner=workspace.owner)
  )
  INSERT INTO saved_query(id,owner,title,statement)
  SELECT i.id,d.owner,i.title,i.statement FROM destination d CROSS JOIN incoming i`,
    )
    .bind(
      ...queries.flatMap(({ title, statement }) => [
        crypto.randomUUID(),
        title.trim(),
        statement,
      ]),
      owner,
      head,
      queries.length,
    )
    .run();
  return empty(meta.changes === queries.length ? 204 : 409);
}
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
  if (body?.action === "restore") return restore(db, owner, head, body.queries);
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
  if (action !== "delete" && !validQuery(body)) return empty(400);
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
