// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { request as send } from "node:http";
import type { Pool, PoolClient } from "pg";
import { access, projectEnabled, organizationPaused } from "./projects.ts";

const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
function reply(status: number, message: string) {
  return Response.json({ message }, { status, headers });
}
const missing = () => new Response(null, { status: 404, headers });

const cap = 30;
export type RunBudget = {
  limit: number;
  used: number;
  nextAt: string | null;
  waitSeconds: number | null;
  monthly: {
    limit: number | null;
    used: number;
    reset: string;
    revision: number;
    editable: boolean;
  };
};

// The ledger defaults to transaction_timestamp(). Use the same clock here,
// including when a waiting admission straddles midnight.
async function budget(
  db: PoolClient,
  team: string,
  org: string,
  editable: boolean,
): Promise<RunBudget> {
  const {
    rows: [row],
  } = await db.query(
    `
    WITH bounds AS (
      SELECT date_trunc('month', now() AT TIME ZONE 'UTC') AS start
    ), hourly AS (
      SELECT at FROM public.pga_events
      WHERE team=$1 AND organization_id=$3 AND action='query-started'
        AND at>statement_timestamp()-interval '1 hour'
      ORDER BY at DESC LIMIT $2
    )
    SELECT (SELECT count(*)::int FROM hourly) AS used,
           (SELECT min(at) FROM hourly)+interval '1 hour' AS next,
           ceil(extract(epoch FROM (SELECT min(at) FROM hourly)+interval '1 hour'-statement_timestamp()))::int AS wait,
           (SELECT count(*)::int FROM public.pga_events
            WHERE team=$1 AND organization_id=$3 AND action='query-started'
              AND at >= b.start AT TIME ZONE 'UTC'
              AND at < (b.start + interval '1 month') AT TIME ZONE 'UTC') AS admissions,
           (b.start + interval '1 month') AT TIME ZONE 'UTC' AS reset,
           l.monthly, coalesce(l.revision,0) AS revision
    FROM bounds b LEFT JOIN (
      SELECT revision,monthly FROM public.pga_run_limits
      WHERE organization=$3 AND team=$1 ORDER BY revision DESC LIMIT 1
    ) l ON true`,
    [team, cap, org],
  );
  return {
    limit: cap,
    used: row.used,
    nextAt: row.next?.toISOString() ?? null,
    waitSeconds: row.wait,
    monthly: {
      limit: row.monthly,
      used: row.admissions,
      reset: row.reset.toISOString(),
      revision: row.revision,
      editable,
    },
  };
}

type Failure = "statement" | "busy" | "stopped" | "unavailable";
type Outcome = { response: Response; failure?: Failure };

function execute(
  socketPath: string,
  image: Buffer,
  sql: Buffer,
  signal: AbortSignal,
) {
  return new Promise<Outcome>((resolve, reject) => {
    const req = send(
      {
        socketPath,
        method: "POST",
        path: "/",
        headers: {
          "x-image-size": image.length,
          "content-length": image.length + sql.length,
        },
        signal: AbortSignal.any([signal, AbortSignal.timeout(22000)]),
      },
      (res) => {
        let output = "";
        res.setEncoding("utf8");
        res.on("data", (chunk) => {
          output += chunk;
          if (output.length > 262144) res.destroy(Error());
        });
        res.on("error", reject);
        res.on("end", () => {
          if (res.statusCode === 429)
            return resolve({
              response: reply(429, "Runner busy. Try again shortly."),
              failure: "busy",
            });
          if (res.statusCode === 503)
            return resolve({
              response: reply(
                503,
                "Run stopped. Check the runner or reduce query time and output.",
              ),
              failure: "stopped",
            });
          if (res.statusCode !== 200) return reject(Error());
          try {
            const response = results(output);
            resolve({
              response,
              failure: response.ok ? undefined : "statement",
            });
          } catch {
            reject(Error());
          }
        });
      },
    );
    req.on("error", reject);
    req.write(image);
    req.end(sql);
  });
}

function results(output: string) {
  // Retain integer and decimal literals exactly as serialized by the native CLI.
  const parse = JSON.parse as (
    text: string,
    reviver: (
      key: string,
      value: unknown,
      context: { source?: string },
    ) => unknown,
  ) => {
    ok: boolean;
    statements: Array<{
      error?: { sqlstate: string; message: string };
      tag: string;
      columns?: { name: string }[];
      rows?: unknown[][];
    }>;
  };
  const parsed = parse(output, (_, v, c) =>
    typeof v === "number" ? c.source : v,
  );
  const error = parsed.statements.find((s) => s.error)?.error;
  if (error)
    return reply(422, (error.sqlstate + " · " + error.message).slice(0, 512));
  const last = parsed.statements.at(-1);
  if (!parsed.ok || !last || typeof last.tag !== "string") throw Error();
  const rows = last.rows ?? [];
  const columns = last.columns ?? [];
  if (
    columns.some((c) => typeof c.name !== "string") ||
    rows.some((row) => !Array.isArray(row) || row.length !== columns.length)
  )
    throw Error();
  return Response.json(
    {
      tag: last.tag,
      columns: columns.map((c) => ({ name: c.name })),
      rows: rows
        .slice(0, 100)
        .map((row) => row.map((v) => (v === null ? null : String(v)))),
      total: rows.length,
    },
    { headers },
  );
}

export async function serverSql(
  pool: Pool,
  team: string,
  actor: { userId: string; organizationId: string },
  request: Request,
  origin: string,
  settings: Record<string, string | undefined> = process.env,
) {
  const socket = process.env.PGARBOR_COMPUTE_SOCKET;
  const id = new URL(request.url).searchParams.get("project");
  if (
    settings.PGARBOR_EXPORT_ONLY === "1" ||
    !socket ||
    !id ||
    !/^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/.test(id) ||
    !["GET", "POST", "PUT"].includes(request.method)
  )
    return missing();
  let change: { revision: number; limit: number | null } | undefined;
  // Hold a database connection only during admission and final authorization.
  async function authorize(
    action: string | null,
    timing?: { start: string; ms: number; failure?: Failure },
  ) {
    const db = await pool.connect();
    let committed = false;
    try {
      await db.query("BEGIN ISOLATION LEVEL READ COMMITTED");
      const grant = await access(db, team, actor, true);
      if (
        !["owner", "admin"].includes(grant?.role ?? "") ||
        !(await projectEnabled(db, team, actor.organizationId, settings))
      )
        return missing();
      const starting = action === "query-started";
      if (
        (starting || action === null) &&
        (await organizationPaused(db, actor.organizationId))
      )
        return missing();
      const owner = grant?.role === "owner";
      if (change && !owner) return missing();
      if (starting || change) {
        await db.query("SELECT pg_advisory_xact_lock(52819, hashtext($1))", [
          team,
        ]);
      }
      const project =
        " FROM pga_projects WHERE team=$1 AND id=$2 AND status='ready'";
      if (
        !starting &&
        !(await db.query("SELECT id" + project, [team, id])).rowCount
      )
        return missing();
      if (starting || action === null) {
        const usage = await budget(db, team, actor.organizationId, owner);
        const month = usage.monthly;
        if (change) {
          if (month.revision !== change.revision)
            return reply(
              409,
              "The team limit changed. Refresh and review it before saving.",
            );
          if (month.limit !== change.limit)
            await db.query(
              "INSERT INTO public.pga_run_limits(organization,team,actor,revision,monthly) VALUES($1,$2,$3,$4,$5)",
              [
                actor.organizationId,
                team,
                actor.userId,
                month.revision + 1,
                change.limit,
              ],
            );
          await db.query("COMMIT");
          committed = true;
          return new Response(null, { status: 204, headers });
        }
        if (!starting) return Response.json(usage, { headers });
        if (month.limit !== null && month.used >= month.limit)
          return reply(
            429,
            month.limit === 0
              ? "Server runs paused by an organization owner."
              : "Monthly team limit reached. Ask an owner or wait until " +
                  month.reset.slice(0, 10) +
                  " UTC.",
          );

        if (usage.used >= usage.limit) {
          return Response.json(
            {
              message:
                "Team run limit reached. Wait for a slot before retrying.",
            },
            {
              status: 429,
              headers: { ...headers, "Retry-After": String(usage.waitSeconds) },
            },
          );
        }
      }
      // Fetch the image only after both admission checks.
      const source = starting
        ? (await db.query("SELECT image" + project, [team, id])).rows[0]
        : null;
      if (starting && !source) return missing();
      const event = await db.query(
        "INSERT INTO pga_events(team,project,actor,action,query_start,query_ms,query_failure) VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING event_id",
        [
          team,
          id,
          actor.userId,
          action,
          timing?.start,
          timing?.ms,
          timing?.failure,
        ],
      );
      await db.query("COMMIT");
      committed = true;
      return starting
        ? {
            image: source.image as Buffer,
            start: event.rows[0].event_id as string,
          }
        : null;
    } finally {
      try {
        if (!committed) await db.query("ROLLBACK");
      } finally {
        db.release();
      }
    }
  }
  if (request.method === "GET") {
    const status = await authorize(null);
    return status instanceof Response ? status : missing();
  }
  const editing = request.method === "PUT";
  if (
    request.headers.get("origin") !== origin ||
    request.headers.get("content-type") !==
      (editing ? "application/json" : "text/plain;charset=UTF-8")
  )
    return reply(403, "Use the console to submit this request.");
  const reader = request.body?.getReader();
  if (!reader)
    return reply(400, editing ? "Provide a monthly limit." : "Enter SQL.");
  let bytes = 0;
  const chunks = [];
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    bytes += value.length;
    if (bytes > (editing ? 128 : 16384)) {
      await reader.cancel();
      return reply(
        413,
        editing ? "Limit request too large." : "Use up to 16 KiB of SQL.",
      );
    }
    chunks.push(value);
  }
  const sql = Buffer.concat(chunks);
  if (editing) {
    const invalid = () =>
      reply(
        400,
        "Use a whole number from 0 to 22,320 or remove the monthly limit.",
      );
    try {
      const { limit, revision } = JSON.parse(sql.toString());
      if (
        !Number.isSafeInteger(revision) ||
        revision < 0 ||
        (limit !== null &&
          (!Number.isInteger(limit) || limit < 0 || limit > 22320))
      )
        return invalid();
      change = { limit, revision };
    } catch {
      return invalid();
    }
    const updated = await authorize(null);
    return updated instanceof Response ? updated : missing();
  }
  if (!sql.toString().trim() || sql.includes(0))
    return reply(400, "Enter SQL.");
  if (request.signal.aborted) return missing();
  const source = await authorize("query-started");
  if (!source || source instanceof Response) return source ?? missing();
  const began = performance.now();
  const { response, failure } = await execute(
    socket,
    source.image,
    sql,
    request.signal,
  ).catch((): Outcome => ({
    response: reply(
      503,
      "Runner unavailable or returned an invalid response. Ask your operator to check the runner.",
    ),
    failure: "unavailable",
  }));
  const disconnected = request.signal.aborted;
  const denied = await authorize(
    // A transport abort can also mean a tab closed or a proxy dropped the client.
    disconnected
      ? "query-disconnected"
      : response.ok
        ? "query-finished"
        : "query-failed",
    {
      start: source.start,
      ms: Math.ceil(performance.now() - began),
      failure: disconnected ? undefined : failure,
    },
  );
  return denied instanceof Response ? denied : response;
}
