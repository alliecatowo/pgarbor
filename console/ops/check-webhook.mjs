// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFileSync } from "node:fs";

// Fail before starting Compose. Never include the secret URL in errors.
try {
  const raw = readFileSync(
    process.env.PGARBOR_ALERT_WEBHOOK_FILE,
    "utf8",
  ).trim();
  const url = new URL(raw);
  if (
    !/^https:\/\/[^\s\\#]+$/.test(raw) ||
    url.username ||
    url.password ||
    !url.hostname
  )
    throw Error();
} catch {
  console.error(
    "Provide one readable HTTPS webhook URL without userinfo or a fragment.",
  );
  process.exitCode = 2;
}
