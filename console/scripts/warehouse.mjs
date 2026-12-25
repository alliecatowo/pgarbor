// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHmac, randomUUID } from "node:crypto";
import { link, lstat, readFile, unlink, open } from "node:fs/promises";
import { isAbsolute, join } from "node:path";

// Called only after comparing the current ledger and evidence to the closed file.
// Keep an explicit projection. Never forward evidence, explanations or new fields.
export async function publishMonth(result, directory, keyFile) {
  const { ledger: report, cash } = result;
  if (
    !report.ended ||
    result.blockers.length ||
    result.billable !== false ||
    !isAbsolute(directory) ||
    !isAbsolute(keyFile)
  )
    throw Error("Invalid export");
  for (const path of [directory, keyFile]) {
    const info = await lstat(path);
    if (
      info.mode & 0o077 ||
      info.uid !== process.getuid() ||
      !(path === directory
        ? info.isDirectory()
        : info.isFile() && info.size === 32)
    )
      throw Error(
        "Use a private output directory and a private 32-byte key file",
      );
  }
  const key = await readFile(keyFile);
  if (key.length !== 32) throw Error("Invalid key");
  // Pin one pseudonym namespace per landing directory, including on racing first runs.
  const binding = createHmac("sha256", key)
    .update("pgarbor:directory:v1")
    .digest("hex");
  await createOnce(directory, ".pgarbor-key-id", binding + "\n");
  const account = createHmac("sha256", key)
    .update("pgarbor:monthly:v1\0")
    .update(report.organization)
    .digest("hex");
  const row = {
    version: 1,
    account,
    utc_month: report.month,
    billable: false,
    currency: result.currency,
    lookup_key: result.lookup_key,
    byte_seconds: report.byte_seconds,
    prepared_bytes: report.prepared_bytes,
    build_ms: report.measured_attempt_ms,
    sql_ms: report.measured_sql_ms ?? "0",
    monthly_revenue_cents: result.monthly_revenue_cents,
    estimated_fee_cents: result.estimated_monthly_fee_cents,
    gross_cost_cents: result.allocated_monthly_cost_cents,
    cloudflare_gross_cents: cash?.cloudflare_gross_cents ?? null,
    cloudflare_credit_cents: cash?.cloudflare_credit_cents ?? null,
    net_cost_cents:
      cash?.allocated_monthly_cost_after_credit_cents ??
      result.allocated_monthly_cost_cents,
    contribution_cents: result.base.monthly_contribution_cents,
    margin_bps: result.base.margin_bps,
    double_cost_margin_bps: result.double_cost.margin_bps,
    meets_target: result.base.meets_target,
    double_cost_meets_target: result.double_cost.meets_target,
  };
  const file = account + "-" + row.utc_month + ".json";
  const created = await createOnce(directory, file, JSON.stringify(row) + "\n");
  return { file, created };
}

async function createOnce(directory, file, body) {
  const destination = join(directory, file);
  const staging = join(directory, "." + randomUUID() + ".tmp");
  const handle = await open(staging, "wx", 0o600);
  // Hard-link a complete file without replacing a concurrent publisher's output.
  try {
    try {
      await handle.writeFile(body);
      await handle.sync();
    } finally {
      await handle.close();
    }
    await link(staging, destination);
  } catch (error) {
    if (error.code !== "EEXIST") throw error;
    const info = await lstat(destination);
    if (
      !info.isFile() ||
      info.mode & 0o077 ||
      info.uid !== process.getuid() ||
      info.size !== Buffer.byteLength(body) ||
      (await readFile(destination, "utf8")) !== body
    )
      throw Error("Conflicting warehouse window");
    return false;
  } finally {
    await unlink(staging).catch((error) => {
      if (error.code !== "ENOENT") throw error;
    });
  }
  return true;
}
