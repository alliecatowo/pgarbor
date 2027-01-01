// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createServer } from "node:http";
import { lstatSync, readFileSync } from "node:fs";
import { isAbsolute } from "node:path";
import {
  createEventEnvelope,
  createTransport,
  getEnvelopeEndpointWithUrlEncodedAuth,
  makeDsn,
  uuid4,
} from "@sentry/core";

const rules = new Map([
  ["PGArborScrapeFailed", "Project metrics are unavailable"],
  ["PGArborTokenExpiring", "Rotate the monitoring token"],
  [
    "PGArborAppBudget",
    "An app reached its daily SQL limit. Check Integrations.",
  ],
  ["PGArborDailyBudget", "Daily SQL allowance reached 90%"],
  [
    "PGArborComputeInterrupted",
    "Check the current save before retrying a write",
  ],
  ["PGArborRepeatedFailures", "Five or more SQL failures in 15 minutes"],
  [
    "PGArborSlowCompute",
    "Compute p95 above two seconds in the last 15 minutes",
  ],
  ["PGArborWriteConflicts", "Three or more conflicts in 15 minutes"],
  ["PGArborFileCapacity", "The project file is at least 90% full"],
  ["PGArborBackupMissing", "Backup upload is unconfirmed"],
  ["PGArborBackupAccessExpiring", "Renew backup access"],
]);
const drill = process.argv[2] === "drill";
const validate = process.argv[2] === "validate";
let url;
try {
  const path =
    validate || drill
      ? process.env.PGARBOR_SENTRY_DSN_FILE
      : "/run/secrets/dsn";
  const file = lstatSync(path);
  if (
    !isAbsolute(path) ||
    !file.isFile() ||
    file.size > 256 ||
    ((validate || drill) &&
      (file.uid !== process.getuid() || file.mode & 0o077))
  )
    throw Error();
  const value = readFileSync(path, "utf8").trim();
  if (
    !/^https:\/\/[a-f0-9]{32}@o\d+\.ingest(?:\.(?:us|de))?\.sentry\.io\/\d+$/.test(
      value,
    )
  )
    throw Error();
  url = getEnvelopeEndpointWithUrlEncodedAuth(makeDsn(value));
} catch {
  console.error(
    "Provide a private Sentry SaaS DSN file owned by you with an absolute path and mode 600.",
  );
  process.exit(2);
}
if (validate) process.exit(0);

const transport = createTransport(
  { bufferSize: 8, recordDroppedEvent: () => {} },
  async ({ body }) => {
    const res = await fetch(url, {
      method: "POST",
      redirect: "error",
      credentials: "omit",
      signal: AbortSignal.timeout(4000),
      headers: { "Content-Type": "application/x-sentry-envelope" },
      body,
    });
    await res.body?.cancel();
    return {
      statusCode: res.status,
      headers: {
        "retry-after": res.headers.get("retry-after"),
        "x-sentry-rate-limits": res.headers.get("x-sentry-rate-limits"),
      },
    };
  },
);

// Never copy annotations, labels, URLs or request bodies into Sentry or logs.
const server = createServer({ requestTimeout: 10000 }, async (req, res) => {
  if (req.method === "GET" && req.url === "/health")
    return res.writeHead(204).end();
  if (req.method !== "POST" || req.url !== "/alerts")
    return res.writeHead(404).end();
  let rule;
  try {
    const chunks = [];
    let size = 0;
    for await (const chunk of req) {
      size += chunk.length;
      if (size > 32768) return res.writeHead(413).end();
      chunks.push(chunk);
    }
    const body = JSON.parse(Buffer.concat(chunks).toString());
    rule = body.groupLabels?.alertname;
    if (!rules.has(rule) || body.status !== "firing")
      return res.writeHead(400).end();
  } catch {
    return res.writeHead(400).end();
  }
  res.writeHead((await deliver(rule)) ? 204 : 503).end();
});
async function deliver(rule) {
  const eventId = uuid4();
  try {
    const result = await transport.send(
      createEventEnvelope({
        event_id: eventId,
        timestamp: Date.now() / 1000,
        platform: "javascript",
        level: "error",
        message: "PGArbor Cloud · " + rules.get(rule),
        fingerprint: ["pgarbor-cloud", rule],
        tags: { rule },
      }),
    );
    if (result?.statusCode >= 200 && result.statusCode < 300) {
      console.log("Sentry accepted", rule, eventId);
      return true;
    }
  } catch {
    /* Transport errors may include the DSN. */
  }
  console.warn("Sentry delivery unconfirmed", rule);
  return false;
}
if (drill) {
  rules.set("PGArborDeliveryTest", "Monitoring delivery test");
  if (!(await deliver("PGArborDeliveryTest"))) process.exitCode = 1;
} else {
  server.maxConnections = 16;
  server.listen(8090);
}
