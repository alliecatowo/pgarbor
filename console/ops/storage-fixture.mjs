// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Test-only preload in the disposable monitor child. Limit the replacement
// to the three fixture directories and leave the host filesystem untouched.
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { join } from "node:path";

const home = process.env.PGARBOR_STACK_HOME;
const data = join(home, "postgres");
const wal = join(data, "pg_wal");
const original = fs.statfsSync;
fs.statfsSync = (path, options) => {
  if (![home, data, wal].includes(path)) return original(path, options);
  const mode = fs.readFileSync(join(home, "pressure-test"), "utf8");
  const stats = { bsize: 4096n, blocks: 26214400n, bavail: 13107200n };
  if (path === data && mode === "low") stats.bavail = 2621440n;
  if (path === wal && mode === "critical") stats.bavail = 0n;
  if (path === home && mode === "unreadable")
    throw Error("Unreadable test filesystem");
  return stats;
};
syncBuiltinESMExports();
