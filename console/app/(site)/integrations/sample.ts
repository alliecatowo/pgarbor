// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Evaluate the instantaneous conditions in console/ops/hosted/alerts.yml.
// Scrape failures and sustained durations need a live collector.
export function inspectSample(text: string, now = Date.now() / 1000) {
  const values = new Map<string, number>();
  for (const line of text.split(/\r?\n/)) {
    if (!line || line.startsWith("#")) continue;
    const match = /^pgarbor_cloud_([a-z0-9_]+) (\d+(?:\.\d+)?)$/.exec(line);
    if (!match || values.has(match[1])) throw Error();
    values.set(match[1], Number(match[2]));
  }
  function read(key: string, max = Number.MAX_SAFE_INTEGER) {
    const n = values.get(key);
    if (n === undefined || !Number.isSafeInteger(n) || n > max) throw Error();
    return n;
  }
  const requests = read("requests_today"),
    limit = read("daily_limit"),
    file = read("file_bytes"),
    capacity = read("file_limit_bytes");
  if (!limit || !capacity) throw Error();
  const capped = read("capped_apps"),
    exhausted = read("exhausted_apps", capped);
  const count = read("requests_15m", 240),
    timed = read("timed_15m", count);
  const p95 = values.get("compute_p95_seconds");
  if (timed ? !Number.isFinite(p95) : p95 !== undefined) throw Error();
  const backup = read("backup_configured", 1),
    soon = now + 259200;
  const alerts: string[] = [];
  if (read("backup_overdue", 1) + read("backup_stalled", 1) > 0)
    alerts.push(
      "Backup upload unconfirmed. Verify the artifact in GitHub Actions.",
    );
  if (backup && read("backup_expiry_seconds") < soon)
    alerts.push(
      "Backup access expired or expires within three days. Reconnect backups.",
    );
  if (read("token_expiry_seconds") < soon)
    alerts.push(
      "Monitoring token expired or expires within three days. Rotate it in Activity.",
    );
  if (requests / limit >= 0.9)
    alerts.push(
      "Daily SQL usage reached 90%. Inspect request volume before midnight UTC.",
    );
  if (file / capacity >= 0.9)
    alerts.push(
      "File usage reached 90%. Download a backup before saving more data.",
    );
  if (exhausted)
    alerts.push("App limit reached. Check App connections in Activity.");
  if (read("unavailable_15m", count) + read("unconfirmed_15m", count) > 0)
    alerts.push(
      "Interrupted SQL. Verify the saved revision before retrying writes.",
    );
  if (read("conflict_15m", count) >= 3)
    alerts.push("Repeated write conflicts. Check concurrent writers.");
  if (read("failed_15m", count) >= 5)
    alerts.push("Repeated failures. Inspect recent errors in Activity.");
  if (timed >= 5 && p95 !== undefined && p95 > 2)
    alerts.push("Slow compute. Review the slowest requests in Activity.");
  return {
    alerts,
    requests,
    limit,
    file,
    capacity,
    capped,
    exhausted,
    p95,
    timed,
    count,
    backup,
  };
}

export const sampleText = `pgarbor_cloud_requests_today 84
pgarbor_cloud_daily_limit 120
pgarbor_cloud_file_bytes 524288
pgarbor_cloud_file_limit_bytes 1048576
pgarbor_cloud_capped_apps 3
pgarbor_cloud_exhausted_apps 1
pgarbor_cloud_requests_15m 12
pgarbor_cloud_timed_15m 10
pgarbor_cloud_compute_p95_seconds 2.6
pgarbor_cloud_backup_configured 1
pgarbor_cloud_backup_expiry_seconds 2000000000
pgarbor_cloud_backup_stalled 0
pgarbor_cloud_backup_overdue 0
pgarbor_cloud_token_expiry_seconds 2000000000
pgarbor_cloud_failed_15m 1
pgarbor_cloud_conflict_15m 1
pgarbor_cloud_unavailable_15m 0
pgarbor_cloud_unconfirmed_15m 0`;
