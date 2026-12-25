// Run separately on a trusted worker. No public listener.
import { Pool } from "pg";
import { run, runMigrations, runOnce } from "graphile-worker";
import { tasks } from "./provision.mjs";
const command = process.argv[2];
if (
  !process.env.DATABASE_URL ||
  !["migrate", "start", "once"].includes(command)
)
  throw Error("Set DATABASE_URL and select migrate, start or once");
const pgPool = new Pool({ connectionString: process.env.DATABASE_URL, max: 5 });
pgPool.on("error", () => console.error("Worker pool lost a connection"));
const options = {
  connectionString: process.env.DATABASE_URL,
  taskList: tasks(pgPool),
  concurrency: 1,
  ...(process.env.PGARBOR_REVIEW_CLEANUP === "true"
    ? { crontab: "*/15 * * * * expireReviews" }
    : {}),
};
try {
  if (command === "migrate") await runMigrations(options);
  if (command === "once") await runOnce(options);
  if (command === "start") await (await run(options)).promise;
} finally {
  await pgPool.end();
}
