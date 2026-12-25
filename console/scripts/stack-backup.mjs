// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { isAbsolute } from "node:path";
import { Client } from "pg";

export async function archiveStack({
  mode,
  file,
  privatePath,
  origin,
  issuer,
  dbPort,
  connectionString,
}) {
  if (process.argv.length !== 3) throw Error();
  const config = file("archive.json");
  privatePath(config);
  const { archive, recipient, maxAgeHours } = JSON.parse(
    readFileSync(config, "utf8"),
  );
  if (
    typeof archive !== "string" ||
    (!isAbsolute(archive) && !/^[a-zA-Z0-9_-]+:[^/]/.test(archive)) ||
    typeof recipient !== "string" ||
    !/^age1[a-z0-9]+$/.test(recipient) ||
    !Number.isInteger(maxAgeHours) ||
    maxAgeHours < 1 ||
    maxAgeHours > 168
  )
    throw Error();
  const env = {
    PATH: process.env.PATH,
    HOME: process.env.HOME,
    PGARBOR_ARCHIVE: archive,
    PGARBOR_RECIPIENT: recipient,
    RCLONE_CONFIG: process.env.RCLONE_CONFIG,
  };
  const latest = file("latest-backup.json");
  if (mode === "backup-status") {
    privatePath(latest);
    const receipt = JSON.parse(readFileSync(latest, "utf8"));
    const now = Date.now();
    const started = Date.parse(receipt.started);
    const verified = Date.parse(receipt.verified);
    const age = now - started;
    if (
      receipt.origin !== origin ||
      receipt.issuer !== issuer ||
      receipt.archive !== archive ||
      receipt.recipient !== recipient ||
      !Number.isFinite(age) ||
      !Number.isFinite(verified) ||
      verified < started ||
      verified > now ||
      age < 0 ||
      age > maxAgeHours * 3600000
    )
      throw Error();
    execFileSync(
      "bash",
      ["scripts/recovery.sh", "verify", receipt.object, receipt.digest],
      { env, stdio: "pipe" },
    );
    console.log(JSON.stringify(receipt));
    return;
  }

  // Serialize writers across schedulers. No owner or bootstrap password enters the dump pipeline.
  const db = new Client({ connectionString, connectionTimeoutMillis: 5000 });
  await db.connect();
  try {
    const binding = await db.query(
      "SELECT pg_try_advisory_lock(51219489) AS locked FROM public.pga_tenant WHERE origin=$1 AND issuer=$2",
      [origin, issuer],
    );
    if (!binding.rows[0]?.locked) throw Error();
    const role = "pga_backup_" + randomBytes(12).toString("hex");
    const pass = randomBytes(32).toString("hex");
    const path = file(role + ".pgpass");
    const expires = new Date(Date.now() + 5 * 60000).toISOString();
    const started = new Date().toISOString();
    let result;
    await db.query(`BEGIN;
      CREATE ROLE ${role} LOGIN PASSWORD '${pass}' VALID UNTIL '${expires}';
      GRANT USAGE ON SCHEMA public TO ${role};
      GRANT SELECT ON public.organization,public.team,public.pga_projects,public.pga_events TO ${role};
      COMMIT`);
    try {
      writeFileSync(path, `127.0.0.1:${dbPort}:postgres:${role}:${pass}\n`, {
        flag: "wx",
        mode: 0o600,
      });
      try {
        result = execFileSync("bash", ["scripts/recovery.sh", "backup"], {
          env: {
            ...env,
            PGHOST: "127.0.0.1",
            PGUSER: role,
            PGPORT: dbPort,
            PGDATABASE: "postgres",
            PGPASSFILE: path,
          },
          stdio: "pipe",
          encoding: "utf8",
        }).trim();
      } finally {
        unlinkSync(path);
      }
    } finally {
      await db.query(`REVOKE SELECT ON public.organization,public.team,public.pga_projects,public.pga_events FROM ${role};
        REVOKE USAGE ON SCHEMA public FROM ${role};
        DROP ROLE ${role}`);
    }
    const [object, digest] = result.split(" ");
    if (
      !/^pgarbor-[0-9a-f-]{36}\.dump\.age$/.test(object) ||
      !/^[0-9a-f]{64}$/.test(digest)
    )
      throw Error();
    const receipt = JSON.stringify({
      started,
      verified: new Date().toISOString(),
      origin,
      issuer,
      archive,
      recipient,
      object,
      digest,
    });
    const record = file(object + ".json");
    writeFileSync(record, receipt + "\n", { flag: "wx", mode: 0o600 });
    const temp = file(role + ".tmp");
    writeFileSync(temp, receipt + "\n", { flag: "wx", mode: 0o600 });
    renameSync(temp, latest);
    console.log(receipt);
  } finally {
    await db.end();
  }
}
