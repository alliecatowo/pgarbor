// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { confirmPassword } from "./github.mjs";
const empty = (status) => new Response(null, { status });

export async function integrations(request, env, auth, session) {
  const owner = session.user.id;
  const sql = (text, ...args) => env.DB.prepare(text).bind(...args);
  if (request.method === "POST") {
    if (request.headers.get("content-type") !== "application/json")
      return empty(415);
    const data = await request.json().catch(() => null);
    const revision = Number(request.headers.get("x-revision"));
    if (
      !Number.isSafeInteger(revision) ||
      revision < 1 ||
      !(
        data?.action === "pause" ||
        (data?.action === "resume" &&
          typeof data.id === "string" &&
          /^[0-9a-f]{32}$/.test(data.id))
      )
    )
      return empty(400);
    if (!(await env.LINKS.limit({ key: owner })).success) return empty(429);
    if (!(await confirmPassword(request, auth, data.password)))
      return empty(403);
    const guard =
      "EXISTS(SELECT 1 FROM workspace w JOIN session s ON s.userId=w.owner WHERE w.owner=? AND w.revision=? AND s.id=?)";
    const args = [owner, revision, session.session.id];
    const changed = await (
      data.action === "pause"
        ? sql(
            `INSERT INTO integration_pause(owner,id) SELECT ?,lower(hex(randomblob(16))) WHERE ${guard} ON CONFLICT DO NOTHING RETURNING id`,
            owner,
            ...args,
          )
        : sql(
            `DELETE FROM integration_pause WHERE owner=? AND id=? AND ${guard} RETURNING id`,
            owner,
            data.id,
            ...args,
          )
    ).first();
    return empty(changed ? 204 : 409);
  } else if (request.method !== "GET") return empty(405);
  // Inventory must include paused grants. Only return descriptive fields.
  const [state, apps, monitoring, repositories, backups] = await env.DB.batch([
    sql("SELECT id,started FROM integration_pause WHERE owner=?", owner),
    sql(
      `SELECT k.id,k.writable,k.branch_name,k.vercel,k.expires,k.last_read,NULL AS preview,NULL AS name,NULL AS repository FROM sql_key k WHERE owner=? AND expires>unixepoch()
     UNION ALL SELECT k.id,k.writable,k.branch_name,k.vercel,min(k.expires,p.expires),k.last_read,p.id,p.name,p.repository FROM preview_sql_key k JOIN live_preview p ON p.id=k.preview WHERE p.owner=? AND k.expires>unixepoch() ORDER BY expires,id`,
      owner,
      owner,
    ),
    sql(
      "SELECT id,expires,last_read FROM metrics_key WHERE owner=? AND expires>unixepoch() ORDER BY expires,id",
      owner,
    ),
    sql(
      "SELECT repository,queries,previews,preview_checks,expires FROM github_access WHERE owner=? AND expires>unixepoch() ORDER BY repository",
      owner,
    ),
    sql(
      "SELECT repository,expires,confirmed FROM github_backup WHERE owner=? AND expires>unixepoch()",
      owner,
    ),
  ]);
  return Response.json({
    pause: state.results[0] ?? null,
    apps: apps.results.map(({ vercel, ...app }) => ({
      ...app,
      vercel: vercel ? JSON.parse(vercel) : null,
    })),
    monitoring: monitoring.results,
    repositories: repositories.results,
    backup: backups.results[0] ?? null,
  });
}
