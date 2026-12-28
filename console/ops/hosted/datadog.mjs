// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { lstatSync, readFileSync } from "node:fs";
import { isAbsolute } from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const alias = process.env.PGARBOR_DD_ALIAS;
const action = process.argv[2];
if (
  !/^[a-z][a-z0-9-]{0,31}$/.test(alias ?? "") ||
  !["start", "stop", "validate"].includes(action)
) {
  console.error(
    "Provide PGARBOR_DD_ALIAS with 1–32 lowercase letters, digits or hyphens starting with a letter.",
  );
  process.exit(2);
}
const env = { ...process.env, PGARBOR_METRICS_UID: String(process.getuid()) };
function credential(path, pattern) {
  if (!path || !isAbsolute(path)) throw Error();
  const file = lstatSync(path);
  if (
    !file.isFile() ||
    file.uid !== process.getuid() ||
    file.mode & 0o077 ||
    file.size > 100 ||
    !pattern.test(readFileSync(path, "utf8"))
  )
    throw Error();
}
if (action === "stop") {
  env.PGARBOR_METRICS_FILE = env.PGARBOR_DD_API_KEY_FILE = "/dev/null";
} else {
  try {
    if (env.PGARBOR_DD_SITE !== "datadoghq.com") throw Error();
    credential(env.PGARBOR_METRICS_FILE, /^pgam_[0-9a-f]{64}$/);
    credential(env.PGARBOR_DD_API_KEY_FILE, /^[0-9a-f]{32}$/);
  } catch {
    console.error(
      "Select Datadog US1 and use absolute paths to separate private files owned by you (mode 600, no trailing newline).",
    );
    process.exit(2);
  }
}
const compose = (...args) =>
  execFileSync(
    "docker",
    ["compose", "-p", "pgarbor-dd-" + alias, "-f", "datadog.yml", ...args],
    {
      cwd: fileURLToPath(new URL(".", import.meta.url)),
      env,
      stdio: "inherit",
    },
  );
if (action === "stop") compose("down");
else {
  compose(
    "run",
    "--rm",
    "--no-deps",
    "datadog",
    "validate",
    "--config=/etc/otelcol/datadog.yaml",
  );
  if (action === "start") compose("up", "-d", "--force-recreate", "--wait");
}
