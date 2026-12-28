// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import assert from "node:assert/strict";
import { Pool } from "pg";

export async function setup(pool, port) {
  const urls = {};
  for (const role of ["pgarbor_owner", "pgarbor_web", "pgarbor_worker"]) {
    const password = randomBytes(32).toString("hex");
    await pool.query(`CREATE ROLE ${role} LOGIN PASSWORD '${password}'`);
    urls[role] = `postgres://${role}:${password}@127.0.0.1:${port}/postgres`;
  }
  await pool.query("ALTER DATABASE postgres OWNER TO pgarbor_owner");
  const run = (mode, quiet = false) =>
    execFileSync(process.execPath, ["scripts/control.mjs", mode], {
      env: {
        PATH: process.env.PATH,
        PGARBOR_MIGRATION_URL: urls.pgarbor_owner,
      },
      stdio: ["ignore", "pipe", quiet ? "pipe" : "inherit"],
      timeout: 90000,
      encoding: "utf8",
    });
  assert.match(run("plan"), /pga_projects/);
  assert.equal(
    (await pool.query("SELECT to_regclass('public.session') AS t")).rows[0].t,
    null,
  );
  run("apply");
  run("apply");
  run("verify");
  await pool.query("GRANT SELECT ON public.session TO pgarbor_worker");
  assert.throws(
    () => run("verify", true),
    (e) => e.status === 1 && e.stderr.includes("schema in worker"),
  );
  await pool.query("REVOKE SELECT ON public.session FROM pgarbor_worker");
  run("verify");
  const worker = new Pool({ connectionString: urls.pgarbor_worker });
  const web = new Pool({ connectionString: urls.pgarbor_web });
  try {
    for (const [service, sql] of [
      [web, "UPDATE pga_projects SET status='queued' WHERE false"],
      [worker, "UPDATE pga_projects SET generation=1 WHERE false"],
      [worker, "SELECT pga_retry(null,'a','b','c',0)"],
      [web, "SELECT * FROM pga_capacity_events"],
      [web, "UPDATE pga_run_limits SET monthly=0 WHERE false"],
      [web, "DELETE FROM pga_run_limits WHERE false"],
      [web, "INSERT INTO pga_run_limits(at) VALUES(now())"],
      [worker, "SELECT * FROM pga_run_limits"],
      [worker, "SELECT * FROM pga_sandbox_events"],
      [web, "DELETE FROM pga_sandbox_events WHERE false"],
      [web, "UPDATE pga_sandbox_events SET status='active' WHERE false"],
      [web, "DELETE FROM pga_owner_pauses WHERE false"],
      [web, "UPDATE pga_owner_pauses SET paused=false WHERE false"],
      [web, "INSERT INTO pga_owner_pauses(at) VALUES(now())"],
      [worker, "SELECT * FROM pga_owner_pauses"],
      [worker, "SELECT pga_project_paused('x')"],
      [web, "DELETE FROM pga_export_windows WHERE false"],
      [worker, "SELECT * FROM pga_export_windows"],
      [web, "SELECT * FROM pga_access_events"],
      [worker, "SELECT * FROM pga_access_events"],
      [web, "DELETE FROM pga_activations WHERE false"],
      [web, "UPDATE pga_capacity SET slots=5 WHERE false"],
      [worker, "SELECT pga_activate('a','b','c',true)"],
      [worker, "SELECT * FROM pga_tenant"],
      [web, "DELETE FROM pga_tenant WHERE false"],
      [worker, "UPDATE pga_events SET payload_bytes=0 WHERE false"],
      [web, "INSERT INTO pga_events(organization_id) VALUES ('other')"],
      [web, "INSERT INTO pga_events(attempt_ms) VALUES (1)"],
      [worker, "INSERT INTO pga_events(query_failure) VALUES ('busy')"],
      [worker, "INSERT INTO pga_events(fixture_revision) VALUES (1)"],
      [worker, "INSERT INTO pga_events(payload_bytes) VALUES (1)"],
      [worker, "SELECT migration_sql FROM pga_reviews"],
      [worker, "SELECT * FROM session"],
      [worker, "SELECT * FROM account"],
      [worker, "UPDATE member SET role='owner' WHERE false"],
      [web, "SELECT * FROM graphile_worker._private_jobs"],
      [web, "UPDATE pga_projects SET image=NULL WHERE false"],
      [web, "DELETE FROM pga_events WHERE false"],
    ]) {
      await assert.rejects(service.query(sql), { code: "42501" });
    }
  } finally {
    await worker.end();
    await web.end();
  }
  console.log(
    "Control plan, repeatable migrations and runtime permissions passed",
  );
  return urls;
}
