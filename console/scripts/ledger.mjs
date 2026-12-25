// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { Pool } from "pg";
import { pathToFileURL } from "node:url";

// Exactly one organization, one statement snapshot. No mutable directory joins.
// Snapshot files are immutable and the pilot currently forbids deleting them.
export async function ledger(db, organization, month) {
  if (!organization || !/^[1-9]\d{3}-(0[1-9]|1[0-2])$/.test(month))
    throw Error("Use an organization ID and YYYY-MM");
  const {
    rows: [summary],
  } = await db.query(
    `
    WITH period AS (
      SELECT $2::timestamp AT TIME ZONE 'UTC' AS start,
             ($2::timestamp + interval '1 month') AT TIME ZONE 'UTC' AS stop
    ), bounds AS (
      SELECT start, least(stop,statement_timestamp()) AS cutoff,stop<=statement_timestamp() AS ended
      FROM period
    )
    SELECT b.ended, b.cutoff,
      count(*) FILTER(WHERE at>=b.start) AS events,
      count(*) FILTER(WHERE reconstructed) AS reconstructed_inputs,
      count(*) FILTER(WHERE action='ready') AS retained_files,
      coalesce(sum(payload_bytes) FILTER(WHERE action='ready'),0) AS retained_bytes,
      floor(coalesce(sum(payload_bytes*extract(epoch FROM b.cutoff-greatest(b.start,at)))
        FILTER(WHERE action='ready'),0)) AS byte_seconds,
      count(*) FILTER(WHERE action='export') AS prepared_exports,
      coalesce(sum(payload_bytes) FILTER(WHERE action='export'),0) AS prepared_bytes,
      count(*) FILTER(WHERE action IN ('ready','export') AND payload_bytes IS NULL) AS missing_sizes,
      count(*) FILTER(WHERE action='ready' AND at>=b.start) AS published,
      count(*) FILTER(WHERE action='ready' AND at>=b.start AND ready_ms IS NULL) AS untimed_publications,
      coalesce(sum(ready_ms) FILTER(WHERE at>=b.start),0) AS published_build_ms,
      count(*) FILTER(WHERE action='failed') AS failed_projects,
      count(*) FILTER(WHERE action='review-created') AS reviews_created,
      count(*) FILTER(WHERE action='attempt-built') AS built_attempts,
      count(*) FILTER(WHERE action='attempt-error') AS failed_attempts,
      coalesce(sum(attempt_ms),0) AS measured_attempt_ms,
      coalesce(sum(attempt_ms) FILTER(WHERE action='attempt-error'),0) AS failed_attempt_ms,
      count(*) FILTER(WHERE action='query-started') AS sql_runs,
      count(*) FILTER(WHERE action='query-started' AND q.ms IS NULL) AS unmeasured_sql_runs,
      count(*) FILTER(WHERE q.outcome='query-disconnected') AS disconnected_sql_runs,
      coalesce(sum(q.ms) FILTER(WHERE q.outcome='query-disconnected'),0) AS disconnected_sql_ms,
      count(*) FILTER(WHERE q.outcome='query-failed') AS failed_sql_runs,
      coalesce(sum(q.ms),0) AS measured_sql_ms,
      coalesce(sum(q.ms) FILTER(WHERE q.outcome='query-failed'),0) AS failed_sql_ms
    FROM bounds b JOIN public.pga_events e
      ON e.organization_id=$1 AND e.at<b.cutoff AND (e.at>=b.start OR e.action='ready')
    -- Assign the entire run to admission, even if it finishes after midnight.
    LEFT JOIN (
      SELECT query_start, query_ms AS ms, action AS outcome FROM public.pga_events
      WHERE organization_id=$1 AND query_start IS NOT NULL
    ) q ON e.action='query-started' AND q.query_start=e.event_id
    GROUP BY b.ended,b.cutoff,b.start
  `,
    [organization, month + "-01"],
  );
  if (!summary) throw Error("No ledger evidence");
  // Keep previously closed statements byte-compatible when no disconnect was recorded.
  if (summary.disconnected_sql_runs === "0") {
    delete summary.disconnected_sql_runs;
    delete summary.disconnected_sql_ms;
  }
  // Preserve existing signed-off baselines for periods without server SQL.
  if (summary.sql_runs === "0") {
    for (const field of [
      "sql_runs",
      "unmeasured_sql_runs",
      "failed_sql_runs",
      "measured_sql_ms",
      "failed_sql_ms",
    ])
      delete summary[field];
  }
  return { organization, month, unit: "UTC", billable: false, ...summary };
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  const connectionString = process.env.PGARBOR_LEDGER_URL;
  try {
    const batch =
      process.argv.length === 4 && process.argv[2] === "--portfolio";
    const url = new URL(connectionString);
    if (
      ![4, 5, 7, 9].includes(process.argv.length) ||
      !["postgres:", "postgresql:"].includes(url.protocol) ||
      !url.hostname ||
      (!["127.0.0.1", "localhost", "[::1]"].includes(url.hostname) &&
        url.searchParams.get("sslmode") !== "verify-full")
    )
      throw Error();
    const db = new Pool({
      connectionString,
      connectionTimeoutMillis: 5000,
      statement_timeout: 30000,
      options: "-c default_transaction_read_only=on",
    });
    try {
      if (batch) {
        const { portfolio, StatementMismatch } =
          await import("./portfolio.mjs");
        const { readFile } = await import("node:fs/promises");
        const client = await db.connect();
        try {
          const manifest = JSON.parse(await readFile(process.argv[3], "utf8"));
          await client.query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");
          const result = await portfolio(manifest, ledger.bind(null, client));
          await client.query("COMMIT");
          console.log(JSON.stringify(result, null, 2));
        } catch (error) {
          console.error(
            error instanceof StatementMismatch
              ? error.message
              : "Portfolio verification failed. Check the statement, unique accounts and closed baselines.",
          );
          process.exitCode = 1;
        } finally {
          client.release(true);
        }
      } else {
        const report = await ledger(db, process.argv[2], process.argv[3]);
        if (process.argv.length === 4)
          console.log(JSON.stringify(report, null, 2));
        else {
          const { reconcile } = await import("./shadow.mjs");
          try {
            console.log(
              JSON.stringify(
                await reconcile(report, process.argv.slice(4)),
                null,
                2,
              ),
            );
          } catch (error) {
            console.error(
              process.argv[5] === "export"
                ? "Warehouse export failed. Verify the baseline, private directory, key file and existing window."
                : error.code === "EEXIST"
                  ? "Baseline already exists. Use verify."
                  : "Shadow comparison failed. Check evidence, baseline and blockers. Run with only the evidence file to inspect.",
            );
            process.exitCode = 1;
          }
        }
      }
    } finally {
      await db.end();
    }
  } catch {
    console.error(
      "Ledger unavailable. Check the read-only PGARBOR_LEDGER_URL, organization ID, UTC YYYY-MM and recorded events.",
    );
    process.exitCode = 1;
  }
}
