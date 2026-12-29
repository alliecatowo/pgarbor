// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// The event references the current workspace. A late response cannot add
// history to a replacement database or recreate a deleted account.
export const beginActivity =
  "INSERT INTO cloud_activity(owner,operation,rewind,source,repository) SELECT owner,?,?,?,? FROM workspace WHERE owner=? AND revision=? AND NOT EXISTS (SELECT 1 FROM query_budget WHERE owner=workspace.owner AND (day>? OR (day=? AND used>=120))) RETURNING id";
export const finishActivity =
  "UPDATE cloud_activity SET outcome=?,elapsed=?,rows=? WHERE owner=? AND id=?";
export const recentActivity =
  "SELECT started,CASE WHEN rewind=1 THEN 'rewind' ELSE operation END AS operation,source,client_id,outcome,elapsed,rows,editor,team,branch,preview,repository FROM cloud_activity WHERE owner=? ORDER BY id DESC LIMIT 240";
export async function activity(db, owner) {
  const [summary, events] = await db.batch([
    db
      .prepare(
        "SELECT unixepoch() AS now, length(image) AS bytes, coalesce((SELECT used FROM query_budget WHERE owner=workspace.owner AND day=date('now')),0) AS used FROM workspace WHERE owner=?",
      )
      .bind(owner),
    db.prepare(recentActivity).bind(owner),
  ]);
  if (!summary.results.length) return new Response(null, { status: 404 });
  return Response.json({
    ...summary.results[0],
    events: events.results.map(
      ({ editor, team, branch, preview, repository, client_id, ...event }) => {
        if (repository) event.repository = repository;
        if (client_id)
          return {
            ...event,
            source: "api",
            client: client_id,
            branch,
            ...(preview ? { preview } : {}),
          };

        return preview
          ? editor
            ? { ...event, preview, reviewer: editor, team, branch }
            : { ...event, preview }
          : editor
            ? { ...event, editor, team, branch }
            : event;
      },
    ),
  });
}
