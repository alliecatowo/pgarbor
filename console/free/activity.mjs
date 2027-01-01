// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// The event references the current workspace. A late response cannot add
// history to a replacement database or recreate a deleted account.
export const beginActivity =
  "INSERT INTO cloud_activity(owner,operation,rewind,source,repository,github_run,github_attempt,github_revision,request_id) SELECT owner,?,?,?,?,?,?,?,lower(hex(randomblob(16))) FROM workspace WHERE owner=? AND revision=? AND NOT EXISTS (SELECT 1 FROM query_budget WHERE owner=workspace.owner AND (day>? OR (day=? AND used>=120))) RETURNING id,request_id";
export const finishActivity =
  "UPDATE cloud_activity SET outcome=?,elapsed=?,rows=?,compute_trace=? WHERE owner=? AND id=?";
export const recentActivity = `SELECT a.started,CASE WHEN a.rewind=1 THEN 'rewind' ELSE a.operation END AS operation,
    a.source,a.client_id,a.outcome,a.elapsed,a.rows,a.editor,a.team,a.branch,a.preview,a.repository,
    a.github_run,a.github_attempt,a.github_revision,
    a.request_id AS requestId,t.cpu_ms AS cpuMs
  FROM cloud_activity a
  LEFT JOIN request_meter m ON m.trace=a.compute_trace AND m.owner=a.owner
  LEFT JOIN sql_timing t ON t.admission=m.id
  WHERE a.owner=? ORDER BY a.id DESC LIMIT 240`;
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
      ({
        editor,
        team,
        branch,
        preview,
        repository,
        client_id,
        github_run,
        github_attempt,
        github_revision,
        ...event
      }) => {
        if (repository) event.repository = repository;
        if (
          event.source === "github" &&
          github_run &&
          github_attempt &&
          github_revision
        )
          event.github = {
            run: github_run,
            attempt: github_attempt,
            revision: github_revision,
          };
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
