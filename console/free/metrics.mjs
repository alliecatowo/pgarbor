// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { totalImages } from "./usage.mjs";
import { createHash, randomBytes, randomUUID } from "node:crypto";
const empty = (status) => new Response(null, { status });
const hash = (value) => createHash("sha256").update(value).digest("hex");
export async function manageMetrics(request, env, owner, auth) {
  const sql = (text, ...args) => env.DB.prepare(text).bind(...args);
  const list = sql(
    "SELECT id,expires,last_read FROM metrics_key WHERE owner=? AND expires>unixepoch() ORDER BY expires,id",
    owner,
  );
  if (request.method === "GET")
    return Response.json({ keys: (await list.all()).results });
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const body = await request.json().catch(() => null);
  if (request.method === "DELETE" && typeof body?.id === "string") {
    const result = await sql(
      "DELETE FROM metrics_key WHERE owner=? AND id=?",
      owner,
      body.id,
    ).run();
    return empty(result.meta.changes ? 204 : 404);
  }
  const revision = Number(request.headers.get("x-revision"));
  if (
    request.method !== "POST" ||
    !Number.isSafeInteger(revision) ||
    revision <= 0 ||
    typeof body?.password !== "string" ||
    !body.password ||
    body.password.length > 128
  )
    return empty(400);
  if (!(await env.LINKS.limit({ key: owner })).success) return empty(429);
  try {
    if (
      !(
        await auth.api.verifyPassword({
          headers: request.headers,
          body: { password: body.password },
        })
      ).status
    )
      return empty(403);
  } catch {
    return empty(403);
  }
  const token = "pgam_" + randomBytes(32).toString("hex");
  const id = randomUUID();
  const [, created, keys] = await env.DB.batch([
    sql(
      "DELETE FROM metrics_key WHERE owner=? AND expires<=unixepoch()",
      owner,
    ),
    sql(
      `INSERT INTO metrics_key(id,owner,digest)
      SELECT ?,owner,? FROM workspace WHERE owner=? AND revision=?
      AND (SELECT count(*) FROM metrics_key WHERE owner=?)<2 RETURNING id`,
      id,
      hash(token),
      owner,
      revision,
      owner,
    ),
    list,
  ]);
  if (!created.results.length) return empty(409);
  return Response.json(
    { id, token, keys: keys.results },
    { headers: { "cache-control": "private, no-store" } },
  );
}

// All labels and names are fixed. The collector never receives project or user input.
function render(info, events) {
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
  if (timings.length)
    gauge(
      "compute_p95_seconds",
      "Nearest rank p95 compute duration among retained timed requests in the last 15 minutes.",
      timings[Math.ceil(timings.length * 0.95) - 1] / 1000,
    );
  return lines.join("\n") + "\n";
}
export async function scrape(request, db) {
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
  const [access, project, events] = await db.batch([
    sql(`UPDATE metrics_key SET last_read=unixepoch() WHERE digest=? AND expires>unixepoch()
         AND (last_read IS NULL OR last_read<=unixepoch()-15) RETURNING id`),
    sql(`SELECT unixepoch() AS now,k.expires,i.current_bytes AS bytes,${totalImages} AS retained,i.preview_bytes,i.staged_bytes,
          coalesce((SELECT used FROM query_budget WHERE owner=w.owner AND day=date('now')),0) AS used,
          (SELECT count(*) FROM workspace_history WHERE owner=w.owner) AS history,
          EXISTS(SELECT 1 FROM editor_checkpoint WHERE owner=w.owner) AS checkpoint,
          (SELECT count(*) FROM active_editor WHERE owner=w.owner) AS editors
        FROM metrics_key k JOIN workspace w ON w.owner=k.owner JOIN image_usage i ON i.owner=w.owner WHERE k.digest=? AND k.expires>unixepoch()`),
    sql(`SELECT a.started,a.outcome,a.elapsed FROM cloud_activity a JOIN metrics_key k ON k.owner=a.owner
      WHERE k.digest=? AND k.expires>unixepoch() AND a.started>unixepoch()-900 ORDER BY a.id DESC LIMIT 240`),
  ]);
  const info = project.results[0];
  if (!info) return empty(401);
  if (!access.results.length)
    return new Response(null, {
      status: 429,
      headers: { "retry-after": "15" },
    });
  return new Response(render(info, events.results), {
    headers: {
      "content-type": "text/plain; version=0.0.4; charset=utf-8",
      "cache-control": "private, no-store",
    },
  });
}
