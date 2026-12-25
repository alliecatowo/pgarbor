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
};

async function budget(db: PoolClient, team: string): Promise<RunBudget> {
  // If the cap falls, the oldest of the last cap admissions releases the next slot.
  const {
    rows: [row],
  } = await db.query(
    `
    SELECT count(*)::int AS used,
           min(at)+interval '1 hour' AS next,
           ceil(extract(epoch FROM min(at)+interval '1 hour'-statement_timestamp()))::int AS wait
    FROM (
      SELECT at FROM public.pga_events
      WHERE team=$1 AND action='query-started' AND at>statement_timestamp()-interval '1 hour'
      ORDER BY at DESC LIMIT $2
    ) recent`,
    [team, cap],
  );
  return {
    limit: cap,
    used: row.used,
    nextAt: row.next?.toISOString() ?? null,
    waitSeconds: row.wait,
  };
}

function execute(
  socketPath: string,
  image: Buffer,
  sql: Buffer,
  signal: AbortSignal,
) {
  return new Promise<Response>((resolve, reject) => {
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
            return resolve(reply(429, "Runner busy. Try again shortly."));
          if (res.statusCode !== 200) return reject(Error());
          try {
            resolve(results(output));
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
    !["GET", "POST"].includes(request.method)
  )
    return missing();
  // Hold a database connection only during admission and final authorization.
  async function authorize(
    action: string | null,
    timing?: { start: string; ms: number },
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
      if (starting) {
        await db.query("SELECT pg_advisory_xact_lock(52819, hashtext($1))", [
          team,
        ]);
        const usage = await budget(db, team);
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
      const source = await db.query(
        "SELECT " +
          (starting ? "image" : "id") +
          " FROM pga_projects WHERE team=$1 AND id=$2 AND status='ready'",
        [team, id],
      );
      if (!source.rowCount) return missing();
      if (action === null)
        return Response.json(await budget(db, team), { headers });
      const event = await db.query(
        "INSERT INTO pga_events(team,project,actor,action,query_start,query_ms) VALUES($1,$2,$3,$4,$5,$6) RETURNING event_id",
        [team, id, actor.userId, action, timing?.start, timing?.ms],
      );
      await db.query("COMMIT");
      committed = true;
      return starting
        ? {
            image: source.rows[0].image as Buffer,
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
  if (
    request.headers.get("origin") !== origin ||
    request.headers.get("content-type") !== "text/plain;charset=UTF-8"
  )
    return reply(403, "Use the console to submit SQL.");
  const reader = request.body?.getReader();
  if (!reader) return reply(400, "Enter SQL.");
  let bytes = 0;
  const chunks = [];
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    bytes += value.length;
    if (bytes > 16384) {
      await reader.cancel();
      return reply(413, "Use up to 16 KiB of SQL.");
    }
    chunks.push(value);
  }
  const sql = Buffer.concat(chunks);
  if (!sql.toString().trim() || sql.includes(0))
    return reply(400, "Enter SQL.");
  if (request.signal.aborted) return missing();
  const source = await authorize("query-started");
  if (!source || source instanceof Response) return source ?? missing();
  const began = performance.now();
  const response = await execute(
    socket,
    source.image,
    sql,
    request.signal,
  ).catch(() =>
    reply(
      503,
      "Run stopped. Check the runner or reduce query time and output.",
    ),
  );
  const denied = await authorize(
    // A transport abort can also mean a tab closed or a proxy dropped the client.
    request.signal.aborted
      ? "query-disconnected"
      : response.ok
        ? "query-finished"
        : "query-failed",
    { start: source.start, ms: Math.ceil(performance.now() - began) },
  );
  return denied instanceof Response ? denied : response;
}
