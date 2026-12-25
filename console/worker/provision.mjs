import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { mkdtemp, readFile, writeFile, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { access, projectEnabled } from "../lib/projects.ts";

const execute = promisify(execFile);
const fixture = `CREATE TABLE varieties (id int PRIMARY KEY, name text, stock int);
INSERT INTO varieties VALUES (1,'Honeycrisp',120),(2,'Fuji',84),(3,'Pink Lady',65);`;

async function build(row) {
  const dir = await mkdtemp(join(tmpdir(), "pgarbor-job-"));
  const file = join(dir, "project.pga");
  const cli = async (...args) => {
    const { stdout } = await execute(
      process.env.PGARBOR_BIN || "pgarbor",
      ["--json", ...args],
      {
        cwd: dir,
        env: { HOME: dir, PATH: process.env.PATH },
        timeout: 30000,
        killSignal: "SIGKILL",
        maxBuffer: 256 * 1024,
      },
    );
    return JSON.parse(stdout);
  };
  try {
    if (row.template === "copy") {
      const input = join(dir, "source.pga");
      await writeFile(input, row.source_image, { mode: 0o600, flag: "wx" });
      await cli("verify", input);
      await cli("branch", "export", "main", "--db", input, "--out", file);
    } else {
      await cli("init", file);
      if (row.template === "orchard") await cli("exec", file, "-c", fixture);
    }
    await cli("verify", file);
    if ((await stat(file)).size > 4000000) throw Error("Pilot size limit");
    return await readFile(file);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

async function finish(pool, row, image, duration = null) {
  const db = await pool.connect();
  try {
    await db.query("BEGIN");
    const actor = { organizationId: row.org, userId: row.creator };
    const current = await access(db, row.team, actor, true);
    const approved = ["admin", "owner"].includes(current?.role);
    const status = approved && image ? "ready" : "failed";
    const result = await db.query(
      "UPDATE pga_projects SET status=$1,image=$2,build_ms=$5,finished_at=now() WHERE team=$3 AND id=$4 AND status='queued' AND generation=$6",
      [
        status,
        status === "ready" ? image : null,
        row.team,
        row.id,
        status === "ready" ? duration : null,
        row.generation,
      ],
    );
    if (result.rowCount)
      await db.query(
        "INSERT INTO pga_events(team,project,actor,action,generation) VALUES($1,$2,'worker',$3,$4)",
        [row.team, row.id, status, row.generation],
      );
    await db.query("COMMIT");
  } catch (error) {
    await db.query("ROLLBACK");
    throw error;
  } finally {
    db.release();
  }
}

export function tasks(pool) {
  return {
    async expireReviews() {
      if (process.env.PGARBOR_REVIEW_CLEANUP !== "true") return;
      const teams =
        process.env.PGARBOR_PROJECT_TEAMS?.split(/\s+/).filter(Boolean);

      await pool.query(
        `WITH expired AS (
        DELETE FROM pga_reviews WHERE expires<=now() AND (team=ANY($1::text[]) OR team IN (SELECT team FROM public.pga_enabled_teams))
        RETURNING team,project
      ) INSERT INTO pga_events(team,project,actor,action)
        SELECT team,project,'worker','review-expired' FROM expired`,
        [teams ?? []],
      );
      await pool.query(
        "DELETE FROM pga_review_deliveries WHERE received_at<now()-interval '7 days'",
      );
    },
    async provision({ id, generation = 0 }, { job }) {
      const {
        rows: [row],
      } = await pool.query(
        `SELECT p.id,p.team,coalesce(p.retried_by,p.creator) AS creator,p.generation,p.template,t."organizationId" AS org,s.image AS source_image
 FROM pga_projects p JOIN "team" t ON t.id=p.team
 LEFT JOIN pga_projects s ON s.id=p.source AND s.team=p.team
 WHERE p.id=$1 AND p.status='queued' AND p.generation=$2`,
        [id, generation],
      );
      if (!row) return;
      const actor = { userId: row.creator, organizationId: row.org };
      const grant = await access(pool, row.team, actor);
      if (
        !["admin", "owner"].includes(grant?.role) ||
        !(await projectEnabled(pool, row.team, row.org))
      ) {
        await finish(pool, row, null);
        return;
      }
      let image;
      const attempt = async (action, elapsed) =>
        pool.query(
          `INSERT INTO pga_events(team,project,actor,action,attempt_key,attempt_ms,generation)
           VALUES($1,$2,'worker',$3,$4,$5,$6) ON CONFLICT DO NOTHING`,
          [
            row.team,
            row.id,
            action,
            job.id + ":" + job.attempts,
            elapsed,
            row.generation,
          ],
        );
      const started = performance.now();
      try {
        image = await build(row);
      } catch {
        try {
          await attempt(
            "attempt-error",
            Math.round(performance.now() - started),
          );
        } finally {
          if (job.attempts >= job.max_attempts) await finish(pool, row, null);
        }
        throw Error("PGArbor file creation or verification failed");
      }
      const elapsed = Math.round(performance.now() - started);
      await attempt("attempt-built", elapsed);
      await finish(pool, row, image, elapsed);
    },
  };
}
