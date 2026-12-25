// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { lstatSync, statfsSync } from "node:fs";
import { join } from "node:path";

const GiB = 1024n ** 3n;

// Observe each mount independently. Never add free space across paths, which
// often share the same volume. A missing parent rules out its descendants.
export function storage(home, probe = statfsSync) {
  const report = { storage_pressure: 0, storage_unknown: 0 };
  let path = home;
  let trusted = true;
  for (const [area, child] of [
    ["stack", ""],
    ["data", "postgres"],
    ["wal", "pg_wal"],
  ]) {
    path = join(path, child);
    let available = -1,
      percent = -1;
    if (trusted) {
      try {
        const dir = lstatSync(path);
        trusted =
          dir.isDirectory() &&
          dir.uid === process.getuid() &&
          !(dir.mode & 0o077);
      } catch {
        trusted = false;
      }
    }
    if (trusted) {
      try {
        const stats = probe(path, { bigint: true });
        const block = stats.frsize || stats.bsize;
        const { blocks, bavail } = stats;
        if (block > 0n && blocks > 0n && bavail >= 0n && bavail <= blocks) {
          const bytes = block * bavail;
          // Round displayed percentages down to hundredths. Alert decisions
          // use the original block counts, including reserved space.
          percent = Number((10000n * bavail) / blocks) / 100;
          available = Number(bytes);
          const level =
            bytes <= GiB || 100n * bavail <= 2n * blocks
              ? 2
              : bytes <= 5n * GiB || 100n * bavail <= 10n * blocks
                ? 1
                : 0;
          report.storage_pressure = Math.max(report.storage_pressure, level);
        }
      } catch {
        // Keep other readable mount measurements even on a probe failure.
      }
    }
    if (available < 0) report.storage_unknown++;
    report[area + "_available_bytes"] = available;
    report[area + "_available_percent"] = percent;
  }
  return report;
}
