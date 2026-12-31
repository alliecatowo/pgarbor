// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";

// Dependencies can change without a new image revision. Use the same snapshot
// expression at confirmation and inside DELETE, including same-count swaps.
// SQL and feedback stay server-side. Ignore routine token usage timestamps.
const snapshot = `json_object(
  'id',p.id,'revision',p.revision,'expires',p.expires,
  'apps',(SELECT json_group_array(json_object('id',id,'branch',branch_name,'save',writable,'vercel',vercel))
    FROM (SELECT id,branch_name,writable,vercel FROM preview_sql_key
          WHERE preview=p.id AND expires>unixepoch() ORDER BY id)),
  'reviews',(SELECT json_group_array(json_object('id',id,'name',reviewer,'team',team,'decision',decision,'note',note,'at',reviewed))
    FROM (SELECT id,reviewer,team,decision,note,reviewed FROM active_review
          WHERE preview=p.id ORDER BY id)),
  'plan',(SELECT json_object('id',id,'branch',branch) FROM preview_plan WHERE preview=p.id AND expires>unixepoch()),
  'imported',(SELECT json_object('head',head,'files',files) FROM preview_import WHERE preview=p.id),
  'reservation',(SELECT id FROM preview_audience WHERE preview=p.id)
)`;
const match = "FROM live_preview p WHERE p.owner=? AND p.id=? AND p.revision=?";
const empty = (status) => new Response(null, { status });
export async function previewRemoval(request, db, owner) {
  if (!["GET", "DELETE"].includes(request.method)) return empty(405);
  const id = new URL(request.url).searchParams.get("id");
  const revision = Number(request.headers.get("x-revision"));
  if (!id || !Number.isSafeInteger(revision) || revision < 1) return empty(400);
  const args = [owner, id, revision];
  const row = await db
    .prepare(`SELECT ${snapshot} AS state ${match}`)
    .bind(...args)
    .first();
  if (!row) return empty(409);
  const guard = createHash("sha256").update(row.state).digest("hex");
  if (request.method === "DELETE") {
    if (request.headers.get("content-type") !== "application/json")
      return empty(415);
    const body = await request.json().catch(() => null);
    if (body?.guard !== guard) return empty(409);
    const result = await db
      .prepare(
        `DELETE FROM cloud_preview WHERE id IN
     (SELECT p.id ${match} AND ${snapshot}=?)`,
      )
      .bind(...args, row.state)
      .run();
    return empty(result.meta.changes ? 204 : 409);
  }
  const state = JSON.parse(row.state);
  return Response.json(
    {
      guard,
      apps: state.apps.map(({ id, branch, save, vercel }) => ({
        name: vercel
          ? JSON.parse(vercel).deployment_id
          : "Token " + id.slice(0, 8),
        branch,
        save: Boolean(save),
      })),
      reviews: state.reviews.map(({ name, team, decision }) => ({
        name,
        team,
        decision,
      })),
      plan: state.plan?.branch ?? null,
      imported: state.imported?.head ?? null,
      reserved: Boolean(state.reservation),
    },
    { headers: { "Cache-Control": "private, no-store" } },
  );
}
