// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { lstatSync, readFileSync } from "node:fs";
import { isAbsolute } from "node:path";

const {
  PGARBOR_DD_SITE,
  PGARBOR_FLEET,
  PGARBOR_DD_API_KEY_FILE: path,
} = process.env;
try {
  if (
    PGARBOR_DD_SITE !== "datadoghq.com" ||
    !/^[a-z][a-z0-9-]{0,31}$/.test(PGARBOR_FLEET ?? "") ||
    !path ||
    !isAbsolute(path) ||
    !lstatSync(path).isFile() ||
    !/^[0-9a-f]{32}$/.test(readFileSync(path, "utf8"))
  )
    throw Error();
} catch {
  console.error(
    "Set PGARBOR_DD_SITE=datadoghq.com, a lowercase fleet alias and the absolute path to a readable 32-character Datadog API key file without a trailing newline.",
  );
  process.exitCode = 2;
}
