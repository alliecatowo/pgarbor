// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";
import { allocatedCash, amount, fields, project } from "./shadow.mjs";
import plans from "../../cloud/plans.json" with { type: "json" };

const header =
  "day_utc,requests,project,preview,migration,github,editor,review,unclassified,storage_samples,mean_image_bytes,peak_image_bytes,timed_requests,sql_cpu_ms,sql_wall_ms,report_id";
const expanded =
  header +
  ",transfer_full_day,sql_response_bytes,file_response_bytes,backup_response_bytes,monitor_response_bytes,api_response_bytes";
const dayMs = 86400000;
function check(ok, message = "Malformed usage CSV") {
  if (!ok) throw Error(message);
}
function count(text, max = Number.MAX_SAFE_INTEGER) {
  const n = amount(text);
  check(n <= BigInt(max), "Usage exceeds reporting bounds");
  return Number(n);
}
// The console writes only dates, integer counters, empty fields and a fixed
// reporting label. Reject additional columns, quoted cells or inferred types.
function collect(text, reportId, month, now, days) {
  const lines = text.trimEnd().split(/\r?\n/);
  const columns = lines.shift();
  check(
    (columns === expanded || columns === header) && lines.length === 31,
    "Use a current 31-day account CSV",
  );
  let previous;
  for (const [index, line] of lines.entries()) {
    const row = line.split(",");
    check(
      row.length === (columns === expanded ? 22 : 16) && row[15] === reportId,
      "Different account or invalid report ID",
    );
    const day = row[0],
      timestamp = Date.parse(day);
    check(
      /^\d{4}-\d\d-\d\d$/.test(day) &&
        Number.isFinite(timestamp) &&
        new Date(timestamp).toISOString().slice(0, 10) === day &&
        timestamp <= now,
    );
    check(
      index === 0 || timestamp === previous + dayMs,
      "Usage dates are not consecutive",
    );
    previous = timestamp;
    // The last row is the export day and can change until UTC midnight.
    if (
      index === 30 ||
      (month !== null && !day.startsWith(month + "-")) ||
      row.slice(1, 15).every((v) => v === "")
    )
      continue;
    const requests = count(row[1], 120);
    check(
      row.slice(2, 9).reduce((n, v) => n + count(v, 120), 0) === requests,
      "Request breakdown differs from total",
    );
    const samples = count(row[9], 24),
      timed = count(row[12], requests);
    if (samples) check(count(row[10], 7340032) <= count(row[11], 7340032));
    else check(row[10] === "" && row[11] === "");
    if (!timed) check(row[13] === "" && row[14] === "");
    const cpu = timed ? count(row[13], timed * 4294967295) : 0;
    if (timed) count(row[14], timed * 4294967295);
    const measured =
      columns === expanded && row.slice(16).some((v) => v !== "");
    const full = measured && count(row[16], 1) === 1;
    const bytes = measured
      ? row.slice(17).reduce((n, v) => n + BigInt(count(v)), 0n)
      : 0n;
    check(
      !days.has(day) || days.get(day).line === line,
      "Overlapping closed dates differ. Check for late timing receipts.",
    );
    days.set(day, { requests, timed, samples, cpu, line, full, bytes });
  }
}

// Reuse the cost reconciliation parser for warehouse handoff. Retain nulls
// for dates without transfer, timing or size observations.
export function closedUsage(exports, now = Date.now()) {
  check(
    exports.length >= 1 && exports.length <= 31,
    "Choose 1 to 31 account CSVs",
  );
  const reportId = exports[0].split(/\r?\n/)[1]?.split(",")[15];
  check(
    /^meter_[a-f0-9]{32}$/.test(reportId ?? ""),
    "Missing usage reporting ID",
  );
  const days = new Map();
  for (const csv of exports) {
    check(
      csv.split(/\r?\n/, 1)[0] === expanded,
      "Use the current 22-column Usage export",
    );
    collect(csv, reportId, null, now, days);
  }
  check(
    days.size > 0,
    "No closed usage days. Export again after UTC midnight.",
  );
  const fields = expanded.split(",");
  const rows = [...days.keys()].sort().map((day) => {
    const values = days.get(day).line.split(",");
    return Object.fromEntries(
      fields.flatMap((field, i) => {
        if (field === "report_id") return [];
        if (field === "day_utc") return [[field, day]];
        return [[field, values[i] === "" ? null : count(values[i])]];
      }),
    );
  });
  return { reportId, rows };
}

export function hostedShadow(evidence, exports, now = Date.now()) {
  fields(evidence, [
    "reference",
    "report_id",
    "month",
    "plan",
    "term",
    "observed",
    "cost_cents",
    "cloudflare",
  ]);
  const { month, report_id, plan, term, reference } = evidence;
  check(
    typeof month === "string" &&
      /^20\d\d-(0[1-9]|1[012])$/.test(month) &&
      typeof report_id === "string" &&
      /^meter_[a-f0-9]{32}$/.test(report_id),
    "Invalid month or report ID",
  );
  check(
    typeof reference === "string" &&
      /^[A-Za-z0-9._-]{1,100}$/.test(reference) &&
      ((plan === "free" && term === null) ||
        (["builder", "team"].includes(plan) &&
          ["month", "year"].includes(term))),
    "Invalid allocation reference or plan",
  );
  fields(evidence.cost_cents, [
    "compute",
    "storage",
    "transfer",
    "shared",
    "support",
  ]);
  const independent = evidence.observed?.response_bytes !== undefined;
  fields(evidence.observed, [
    "requests",
    "sql_cpu_ms",
    ...(independent ? ["response_bytes"] : []),
  ]);
  const cash = allocatedCash(evidence);
  const days = new Map();
  for (const csv of exports) collect(csv, report_id, month, now, days);
  const start = new Date(month + "-01T00:00:00Z");
  const end = Date.UTC(start.getUTCFullYear(), start.getUTCMonth() + 1, 1);
  const expected = (end - start.getTime()) / dayMs;
  const sum = (key) => [...days.values()].reduce((n, row) => n + row[key], 0);
  const requests = sum("requests"),
    cpu = sum("cpu"),
    timed = sum("timed"),
    samples = sum("samples");
  const responseBytes = [...days.values()].reduce((n, d) => n + d.bytes, 0n);
  const fullDays = [...days.values()].filter((d) => d.full).length;
  const variance = {
    response_bytes: independent
      ? String(amount(evidence.observed.response_bytes) - responseBytes)
      : null,
    requests: String(amount(evidence.observed.requests) - BigInt(requests)),
    sql_cpu_ms: String(amount(evidence.observed.sql_cpu_ms) - BigInt(cpu)),
  };
  const blockers = [];
  if (now < end) blockers.push("open_period");
  if (days.size !== expected) blockers.push("missing_days");
  if (timed !== requests) blockers.push("missing_sql_timing");
  if (samples !== expected * 24) blockers.push("incomplete_storage_sampling");
  if (variance.requests !== "0") blockers.push("request_variance");
  if (variance.sql_cpu_ms !== "0") blockers.push("cpu_variance");
  if (fullDays !== expected) blockers.push("incomplete_transfer_days");
  if (!independent) blockers.push("missing_transfer_observation");
  else if (variance.response_bytes !== "0") blockers.push("transfer_variance");
  return {
    format: "pgarbor-hosted-shadow-v1",
    reference,
    month,
    billable: false,
    currency: "USD",
    amount_due_cents: "0",
    lookup_key: plan === "free" ? null : plans[plan].product + "_" + term,
    term_price_cents: plan === "free" ? "0" : String(plans[plan][term]),
    coverage: {
      days: days.size,
      expected_days: expected,
      requests,
      timed_requests: timed,
      sql_cpu_ms: cpu,
      storage_samples: samples,
      transfer_full_days: fullDays,
      response_bytes: String(responseBytes),
    },
    variance,
    blockers,
    ...project([evidence]),
    cash,
  };
}
if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    const [file, ...paths] = process.argv.slice(2);
    check(
      file && paths.length >= 1 && paths.length <= 31,
      "Usage: mise run hosted-shadow allocation.json usage.csv [usage2.csv ...]",
    );
    const result = hostedShadow(
      JSON.parse(await readFile(file, "utf8")),
      await Promise.all(paths.map((p) => readFile(p, "utf8"))),
    );
    console.log(JSON.stringify(result, null, 2));
    if (result.blockers.length) process.exitCode = 1;
  } catch (error) {
    console.error(
      error instanceof SyntaxError || error.code
        ? "Could not read allocation or CSV files"
        : error.message,
    );
    process.exitCode = 2;
  }
}
