// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { confirmPassword, uuid } from "./github.mjs";
const empty = (status) => new Response(null, { status });

const validLimit = (n) =>
  n === null || (Number.isSafeInteger(n) && n >= 1 && n <= 120);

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
        ((data?.action === "pause-app" || data?.action === "resume-app") &&
          uuid(data.id) &&
          (data.preview === null || uuid(data.preview)) &&
          Number.isSafeInteger(data.version) &&
          data.version >= 0) ||
        (data?.action === "limit" &&
          uuid(data.id) &&
          (data.preview === null || uuid(data.preview)) &&
          validLimit(data.previous) &&
          validLimit(data.limit) &&
          data.previous !== data.limit) ||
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
    if (["limit", "pause-app", "resume-app"].includes(data.action)) {
      // Compare the state reviewed by this owner. Neither operation reissues
      // a credential, extends its lifetime or resets its UTC counter.
      const limit = data.action === "limit";
      const resume = data.action === "resume-app";
      const assignment = limit
        ? "daily_limit=?"
        : "access_version=access_version+1, paused_at=" +
          (resume ? "NULL" : "unixepoch()");
      const grant =
        "id=? AND expires>unixepoch() AND " +
        (limit
          ? "branch_name IS NOT NULL AND daily_limit IS ?"
          : "access_version=? AND " +
            (resume
              ? "paused_at IS NOT NULL AND NOT EXISTS (SELECT 1 FROM integration_pause WHERE owner=?)"
              : "paused_at IS NULL"));
      const values = limit
        ? [data.limit, data.id, data.previous, owner]
        : [data.id, data.version, ...(resume ? [owner] : []), owner];
      const updated = await (
        data.preview
          ? sql(
              `UPDATE preview_sql_key SET ${assignment} WHERE ${grant}
           AND preview IN (SELECT id FROM live_preview WHERE owner=? AND id=?)
           AND ${guard} RETURNING id`,
              ...values,
              data.preview,
              ...args,
            )
          : sql(
              `UPDATE sql_key SET ${assignment} WHERE ${grant} AND owner=? AND ${guard} RETURNING id`,
              ...values,
              ...args,
            )
      ).first();
      return empty(updated ? 204 : 409);
    }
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
  const [state, apps, monitoring, repositories, backups] = await env.DB.batch(
    inventory(sql, owner),
  );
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

function inventory(sql, owner) {
  return [
    sql("SELECT id,started FROM integration_pause WHERE owner=?", owner),
    sql(
      `SELECT k.id,k.writable,k.branch_name,k.vercel,k.expires,k.last_read,
      k.paused_at,k.access_version,k.daily_limit,CASE WHEN k.usage_day=date('now') THEN k.daily_used ELSE 0 END AS used_today,NULL AS preview,NULL AS name,NULL AS repository FROM sql_key k WHERE owner=? AND expires>unixepoch()
     UNION ALL SELECT k.id,k.writable,k.branch_name,k.vercel,min(k.expires,p.expires),k.last_read,
      k.paused_at,k.access_version,k.daily_limit,CASE WHEN k.usage_day=date('now') THEN k.daily_used ELSE 0 END,p.id,p.name,p.repository FROM preview_sql_key k JOIN live_preview p ON p.id=k.preview WHERE p.owner=? AND k.expires>unixepoch() ORDER BY expires,id`,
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
  ];
}

// Collect only outgoing access. A personal account can also belong to
// unrelated organizations, even ones with identical team or project names.
export async function accessReview(db, owner) {
  const sql = (text, ...args) => db.prepare(text).bind(...args);
  const [
    project,
    protectedBranches,
    people,
    reviews,
    state,
    apps,
    monitoring,
    repositories,
    backups,
  ] = await db.batch([
    sql(
      `SELECT w.name,w.revision,unixepoch() captured,o.name organization,s.org IS NOT NULL required
      FROM workspace w LEFT JOIN cloud_org o ON o.owner=w.owner LEFT JOIN team_sso s ON s.org=o.id WHERE w.owner=?`,
      owner,
    ),
    sql(
      "SELECT branch FROM branch_protection WHERE owner=? ORDER BY branch",
      owner,
    ),
    sql(
      `SELECT t.name team,u.name account,wp.principal IS NOT NULL work,m.accepted,
      CASE WHEN m.accepted=1 AND m.revision=w.revision AND m.expires>unixepoch() THEN m.expires END shared,
      e.expires editing
      FROM cloud_org o JOIN workspace w ON w.owner=o.owner JOIN cloud_team t ON t.org=o.id
      JOIN team_member m ON m.team=t.id JOIN user u ON u.id=m.recipient
      LEFT JOIN workplace wp ON wp.org=o.id AND wp.principal=m.recipient
      LEFT JOIN active_editor e ON e.member=m.id AND e.owner=o.owner
      WHERE o.owner=? ORDER BY t.name,u.name`,
      owner,
    ),
    sql(
      `SELECT r.team,r.reviewer account,p.name,r.revision,r.expires,p.repository
      FROM active_review r JOIN live_preview p ON p.id=r.preview AND p.owner=r.owner
      WHERE r.owner=? ORDER BY r.team,r.reviewer,r.name`,
      owner,
    ),
    ...inventory(sql, owner),
  ]);
  const snapshot = project.results[0];
  if (!snapshot) return empty(404);
  const grants = [];
  function add(
    group,
    principal,
    access,
    scope,
    expires = null,
    save = false,
    paused = false,
  ) {
    grants.push({
      group,
      principal,
      access,
      scope,
      expires,
      save,
      paused: paused || (group !== "People" && !!state.results.length),
    });
  }
  for (const m of people.results) {
    const name =
      m.account +
      " · " +
      m.team +
      " · " +
      (m.work ? "Work profile" : "Personal");
    if (m.editing)
      add("People", name, "Editor", "All branches", m.editing, true);
    if (m.shared)
      add(
        "People",
        name,
        "Download",
        "All branches · r" + snapshot.revision,
        m.shared,
      );
    if (!m.shared && !m.editing)
      add(
        "People",
        name,
        m.accepted ? "Member" : "Invitation",
        "No direct project grant",
      );
  }
  const preview = (row) =>
    [row.repository, row.name].filter(Boolean).join(" · ");
  for (const r of reviews.results)
    add(
      "People",
      r.account + " · " + r.team,
      "Preview review",
      preview(r) + " · r" + r.revision,
      r.expires,
    );
  for (const k of apps.results) {
    const identity = k.vercel ? JSON.parse(k.vercel) : null;
    const name = identity
      ? "Vercel · " +
        identity.team +
        " · " +
        (identity.deployment_id || identity.project_id)
      : "SQL token";
    const target = k.preview ? "Preview · " + preview(k) : "Project";
    add(
      "Apps",
      name + " · " + k.id.slice(0, 8),
      (k.writable ? "Can save" : "Discard only") +
        (k.daily_limit == null ? "" : " · Daily limit " + k.daily_limit) +
        (k.paused_at ? " · Individually paused" : ""),
      target + " · " + (k.branch_name || "All branches"),
      k.expires,
      !!k.writable,
      !!k.paused_at,
    );
  }
  for (const row of monitoring.results)
    add(
      "Automation",
      "Metrics · " + row.id.slice(0, 8),
      "Monitor",
      "Project metrics",
      row.expires,
    );
  for (const row of repositories.results)
    add(
      "Automation",
      row.repository,
      "GitHub Actions",
      [
        row.queries && "SQL",
        row.previews && "PR previews",
        row.preview_checks && "Preview checks",
      ]
        .filter(Boolean)
        .join(" · "),
      row.expires,
    );
  for (const row of backups.results)
    add(
      "Automation",
      row.repository,
      "Backup",
      "Encrypted project export",
      row.expires,
    );
  return Response.json(
    {
      version: 1,
      project: snapshot.name,
      revision: snapshot.revision,
      captured: snapshot.captured,
      organization: snapshot.organization,
      requireTeamSso: Boolean(snapshot.required),
      pausedSince: state.results[0]?.started ?? null,
      protectedBranches: protectedBranches.results.map((row) => row.branch),
      grants,
    },
    { headers: { "cache-control": "private, no-store" } },
  );
}
