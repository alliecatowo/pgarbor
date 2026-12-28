// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { mkdir, readFile, writeFile, rm } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { usageCsv, scopes, channels } from "../lib/usage-csv.ts";
import { fields } from "./shadow.mjs";

class CollectionError extends Error {}
function requireValue(condition, message = "Unexpected usage result") {
  if (!condition) throw new CollectionError(message);
}

function query(ids) {
  // Wrangler has no parameter binding here. Only the validated opaque IDs
  // enter the query. Each account returns a single row of aggregate counters.
  requireValue(
    ids.length &&
      ids.every(
        (id) => typeof id === "string" && /^meter_[a-f0-9]{32}$/.test(id),
      ),
    "Invalid reporting ID",
  );
  return `SELECT m.report_id, date('now') today, m.day since, m.transfer_start,
 (SELECT json_group_array(json_object('day',day,'scope',scope,'requests',requests,'timed',timed,'cpu_ms',cpu_ms,'wall_ms',wall_ms))
  FROM (SELECT day,scope,sum(units) requests,count(t.admission) timed,sum(t.cpu_ms) cpu_ms,sum(t.wall_ms) wall_ms
  FROM request_meter r LEFT JOIN sql_timing t ON t.admission=r.id WHERE r.owner=m.owner AND day BETWEEN date('now','-30 days') AND date('now') GROUP BY day,scope)) requests,
 (SELECT json_group_array(json_object('day',day,'samples',samples,'mean_bytes',mean_bytes,'peak_bytes',peak_bytes))
  FROM (SELECT date(hour*3600,'unixepoch') day,count(*) samples,round(avg(bytes)) mean_bytes,max(bytes) peak_bytes
  FROM image_sample s WHERE s.owner=m.owner AND hour BETWEEN unixepoch(date('now','-30 days'))/3600 AND unixepoch()/3600 GROUP BY day)) samples,
 (SELECT json_group_array(json_object('day',day,'scope',scope,'bytes',bytes))
  FROM response_meter b WHERE b.owner=m.owner AND day BETWEEN date('now','-30 days') AND date('now')) transfers
 FROM meter_start m WHERE m.report_id IN (${ids.map((id) => "'" + id + "'").join(",")})`;
}

function wrangler(sql, mode) {
  const output = execFileSync(
    "wrangler",
    ["d1", "execute", "pgarbor-free", mode, "--json", "--command", sql],
    {
      cwd: new URL("../free/", import.meta.url),
      encoding: "utf8",
      timeout: 60000,
      maxBuffer: 8 * 1024 * 1024,
      stdio: ["ignore", "pipe", "pipe"],
    },
  );
  const result = JSON.parse(output);
  requireValue(result.length === 1 && result[0].success === true);
  return result[0].results;
}
const date = (value) =>
  typeof value === "string" &&
  /^20\d\d-\d\d-\d\d$/.test(value) &&
  new Date(value).toISOString().startsWith(value);
const counter = (value) => Number.isSafeInteger(value) && value >= 0;
function decode(row) {
  requireValue(date(row.today) && date(row.since) && date(row.transfer_start));
  const requests = JSON.parse(row.requests),
    transfers = JSON.parse(row.transfers),
    samples = JSON.parse(row.samples);
  for (const item of requests) {
    requireValue(
      date(item.day) &&
        Object.hasOwn(scopes, item.scope) &&
        counter(item.requests) &&
        counter(item.timed) &&
        item.timed <= item.requests,
    );
    for (const n of [item.cpu_ms, item.wall_ms])
      requireValue(item.timed ? counter(n) : n === null);
  }
  for (const item of transfers)
    requireValue(
      date(item.day) &&
        Object.hasOwn(channels, item.scope) &&
        counter(item.bytes),
    );
  for (const item of samples)
    requireValue(
      date(item.day) &&
        counter(item.samples) &&
        counter(item.mean_bytes) &&
        counter(item.peak_bytes),
    );
  return usageCsv({ ...row, requests, transfers, samples });
}

export async function collectUsage(accounts, root, mode, execute = wrangler) {
  requireValue(
    Array.isArray(accounts) &&
      accounts.length > 0 &&
      accounts.length <= 100 &&
      typeof root === "string" &&
      root.length &&
      ["--local", "--remote"].includes(mode),
    "Usage: mise run hosted-usage accounts.json DIRECTORY --local|--remote",
  );
  const targets = new Map(),
    names = new Set();
  for (const account of accounts) {
    fields(account, ["alias", "report_id"]);
    const { alias, report_id } = account;
    requireValue(
      typeof alias === "string" &&
        /^[a-z][a-z0-9_-]{0,47}$/.test(alias) &&
        !names.has(alias) &&
        !targets.has(report_id),
      "Invalid alias or duplicate account",
    );
    targets.set(report_id, alias);
    names.add(alias);
  }
  const ids = [...targets.keys()];
  const files = new Map();
  let today;
  const queries = [];
  for (let i = 0; i < ids.length; i += 10)
    queries.push(query(ids.slice(i, i + 10)));
  for (const sql of queries) {
    for (const row of await execute(sql, mode)) {
      today ??= row.today;
      requireValue(
        row.today === today,
        "UTC day changed during collection. Retry.",
      );
      const name = targets.get(row.report_id);
      requireValue(name && !files.has(name), "Unexpected or duplicate account");
      files.set(name, decode(row));
    }
  }
  requireValue(
    files.size === targets.size,
    "Missing account. Check reporting IDs and account deletion.",
  );
  await mkdir(root, { recursive: true, mode: 0o700 });
  const destination = join(root, today);
  await mkdir(destination, { mode: 0o700 });
  try {
    for (const [name, body] of files)
      await writeFile(join(destination, name + ".csv"), body, {
        mode: 0o600,
        flag: "wx",
      });
    await writeFile(
      join(destination, "complete.json"),
      JSON.stringify({
        day: today,
        accounts: files.size,
        source: mode.slice(2),
      }) + "\n",
      { mode: 0o600, flag: "wx" },
    );
  } catch (error) {
    await rm(destination, { recursive: true, force: true });
    throw error;
  }
  return { day: today, accounts: files.size, source: mode.slice(2) };
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    const [manifest, root, mode, ...extra] = process.argv.slice(2);
    requireValue(
      manifest && root && mode && !extra.length,
      "Usage: mise run hosted-usage accounts.json DIRECTORY --local|--remote",
    );
    const summary = await collectUsage(
      JSON.parse(await readFile(manifest, "utf8")),
      root,
      mode,
    );
    console.log(JSON.stringify(summary));
  } catch (error) {
    console.error(
      error instanceof CollectionError
        ? error.message
        : error.code === "EEXIST"
          ? "Collection already exists. Choose a fresh directory."
          : "Collection failed. Check manifest, private directory and Wrangler access.",
    );
    process.exitCode = 1;
  }
}
