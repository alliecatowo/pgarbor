// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { totalImages } from "./usage.mjs";
import { hash, manageTokens } from "./tokens.mjs";
const empty = (status) => new Response(null, { status });
export const manageMetrics = (...args) => manageTokens(...args, "metrics");

// All labels and names are fixed. The collector never receives project or user input.
function render(info, events, apps) {
  const now = info.now;
  const timings = events
    .filter((e) => e.elapsed !== null)
    .map((e) => e.elapsed)
    .sort((a, b) => a - b);
  const lines = [];
  function gauge(name, description, value) {
    const key = "pgarbor_cloud_" + name;
    lines.push(
      "# HELP " + key + " " + description,
      "# TYPE " + key + " gauge",
      key + " " + value,
    );
  }
  gauge(
    "backup_configured",
    "One when a backup connection exists, including expired grants.",
    info.backup_configured,
  );
  gauge(
    "backup_overdue",
    "One after 36 hours without an upload confirmation on a configured schedule.",
    info.backup_overdue,
  );
  gauge(
    "backup_stalled",
    "One when the latest backup attempt was unconfirmed after 15 minutes.",
    info.backup_stalled,
  );
  if (info.backup_configured)
    gauge(
      "backup_expiry_seconds",
      "Unix time when the backup grant expires.",
      info.backup_expires,
    );
  if (info.backup_confirmed)
    gauge(
      "backup_confirmed_seconds",
      "Unix time of the latest workflow upload confirmation.",
      info.backup_confirmed,
    );
  gauge(
    "response_bytes_today",
    "Prepared account response body bytes today UTC before compression.",
    info.response_bytes,
  );
  gauge("file_bytes", "Current project file size in bytes.", info.bytes);
  gauge(
    "retained_image_bytes",
    "Total logical database bytes including history, checkpoints, previews and staged images.",
    info.retained,
  );
  gauge(
    "preview_bytes",
    "Retained database preview bytes, including copies awaiting cleanup.",
    info.preview_bytes,
  );
  gauge(
    "staged_bytes",
    "Retained migration candidate image bytes.",
    info.staged_bytes,
  );
  gauge("file_limit_bytes", "Maximum project file size in bytes.", 1048576);
  gauge(
    "requests_today",
    "Owner requests charged since midnight UTC across projects.",
    info.used,
  );
  gauge(
    "capped_apps",
    "Active project and preview connections with individual daily limits.",
    apps.capped,
  );
  gauge(
    "exhausted_apps",
    "Active connections at or above their individual daily limit this UTC day.",
    apps.exhausted,
  );
  gauge("daily_limit", "Daily Cloud SQL request allowance per account.", 120);
  gauge(
    "restore_points",
    "Available ordinary save history entries.",
    info.history,
  );
  gauge(
    "protected_checkpoint",
    "One when a protected editor checkpoint exists.",
    info.checkpoint,
  );
  gauge(
    "active_editors",
    "Unexpired editor grants for the project.",
    info.editors,
  );
  gauge(
    "token_expiry_seconds",
    "Unix time when this scrape token expires.",
    info.expires,
  );
  gauge(
    "requests_15m",
    "Retained project requests admitted in the last 15 minutes.",
    events.length,
  );
  for (const outcome of ["failed", "conflict", "unavailable"]) {
    gauge(
      outcome + "_15m",
      "Retained " + outcome + " requests in the last 15 minutes.",
      events.filter((e) => e.outcome === outcome).length,
    );
  }
  gauge(
    "unconfirmed_15m",
    "Retained pending requests older than a minute in the last 15 minutes.",
    events.filter((e) => e.outcome === "pending" && now - e.started > 60)
      .length,
  );
  gauge(
    "window_full",
    "One if the 15 minute window reached the 240 event retention cap.",
    Number(events.length === 240),
  );
  gauge(
    "timed_15m",
    "Retained requests with compute timings in the last 15 minutes.",
    timings.length,
  );
  if (timings.length)
    gauge(
      "compute_p95_seconds",
      "Nearest rank p95 compute duration among retained timed requests in the last 15 minutes.",
      timings[Math.ceil(timings.length * 0.95) - 1] / 1000,
    );
  return lines.join("\n") + "\n";
}
export async function scrape(request, db, attribute) {
  if (
    request.method !== "GET" ||
    request.headers.has("cookie") ||
    request.headers.has("origin") ||
    new URL(request.url).search
  )
    return empty(403);
  const bearer = request.headers.get("authorization");
  if (!/^Bearer pgam_[a-f0-9]{64}$/.test(bearer)) return empty(401);
  const digest = hash(bearer.slice(7));
  const sql = (text) => db.prepare(text).bind(digest);
  const [access, project, events, apps] = await db.batch([
    sql(`UPDATE metrics_key SET last_read=unixepoch() WHERE digest=? AND expires>unixepoch() AND owner NOT IN (SELECT owner FROM integration_pause)
         AND (last_read IS NULL OR last_read<=unixepoch()-15) RETURNING id`),
    sql(`SELECT unixepoch() AS now,k.owner,k.expires,(SELECT coalesce(sum(bytes),0) FROM response_meter WHERE owner=k.owner AND day=date('now')) AS response_bytes,i.current_bytes AS bytes,${totalImages} AS retained,i.preview_bytes,i.staged_bytes,
          b.owner IS NOT NULL AS backup_configured,coalesce(b.overdue,0) AS backup_overdue,
          coalesce(b.stalled,0) AS backup_stalled,b.expires AS backup_expires,b.confirmed AS backup_confirmed,
          coalesce((SELECT used FROM query_budget WHERE owner=w.owner AND day=date('now')),0) AS used,
          (SELECT count(*) FROM workspace_history WHERE owner=w.owner) AS history,
          EXISTS(SELECT 1 FROM editor_checkpoint WHERE owner=w.owner) AS checkpoint,
          (SELECT count(*) FROM active_editor WHERE owner=w.owner) AS editors
        FROM metrics_key k JOIN workspace w ON w.owner=k.owner JOIN image_usage i ON i.owner=w.owner LEFT JOIN backup_health b ON b.owner=w.owner WHERE k.digest=? AND k.expires>unixepoch() AND k.owner NOT IN (SELECT owner FROM integration_pause)`),
    sql(`SELECT a.started,a.outcome,a.elapsed FROM cloud_activity a JOIN metrics_key k ON k.owner=a.owner
      WHERE k.digest=? AND k.expires>unixepoch() AND k.owner NOT IN (SELECT owner FROM integration_pause) AND a.started>unixepoch()-900 ORDER BY a.id DESC LIMIT 240`),
    sql(`WITH account AS (
      SELECT owner FROM metrics_key WHERE digest=? AND expires>unixepoch()
      AND owner NOT IN (SELECT owner FROM integration_pause)
    ), grants AS (
      SELECT daily_limit,usage_day,daily_used FROM sql_key WHERE owner IN account AND paused_at IS NULL AND expires>unixepoch()
      UNION ALL
      SELECT k.daily_limit,k.usage_day,k.daily_used FROM preview_sql_key k
      JOIN live_preview p ON p.id=k.preview WHERE p.owner IN account AND k.paused_at IS NULL AND k.expires>unixepoch()
    )
    SELECT count(daily_limit) capped, count(*) FILTER (
      WHERE usage_day=date('now') AND daily_used>=daily_limit
    ) exhausted FROM grants`),
  ]);
  const info = project.results[0];
  if (!info) return empty(401);
  if (!access.results.length)
    return new Response(null, {
      status: 429,
      headers: { "retry-after": "15" },
    });
  attribute?.(info.owner);
  return new Response(render(info, events.results, apps.results[0]), {
    headers: {
      "content-type": "text/plain; version=0.0.4; charset=utf-8",
      "cache-control": "private, no-store",
    },
  });
}
