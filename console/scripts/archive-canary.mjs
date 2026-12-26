// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { randomUUID } from "node:crypto";
import { isAbsolute, join } from "node:path";
import { inventory, inventoryQuery } from "./image-inventory.mjs";
import { recoveryCluster } from "./recovery-cluster.mjs";

process.umask(0o077);
let stage = "check the destination and public recipient";
try {
  const archive = process.argv[2],
    recipient = process.env.PGARBOR_RECIPIENT;
  const { PGARBOR_BIN: bin, RCLONE_CONFIG } = process.env;
  if (
    process.argv.length !== 3 ||
    !bin ||
    !isAbsolute(bin) ||
    !/^age1[a-z0-9]{58,4096}$/.test(recipient) ||
    !(
      isAbsolute(archive) ||
      (/^[a-zA-Z0-9_-]+:[a-z0-9-]+\/canary$/.test(archive) &&
        RCLONE_CONFIG &&
        isAbsolute(RCLONE_CONFIG))
    )
  )
    throw Error();
  const receipt = recoveryCluster(
    (next) => {
      const old = stage;
      stage = next;
      return old;
    },
    ({ run, env }) => {
      stage = "create a synthetic project";
      const id = randomUUID();
      const file = join(env.PGHOST, "canary.pga");
      run(bin, ["init", file]);
      run(bin, [
        "exec",
        file,
        "-c",
        `CREATE TABLE archive_canary(marker text); INSERT INTO archive_canary VALUES ('${id}');`,
      ]);
      const sql = (query) =>
        run("psql", ["-XwAt", "-v", "ON_ERROR_STOP=1", "-c", query]);
      sql(`CREATE TABLE organization (id text PRIMARY KEY);
      CREATE TABLE team (id text PRIMARY KEY, "organizationId" text REFERENCES organization);
      CREATE TABLE pga_projects (id uuid PRIMARY KEY, team text REFERENCES team,
        generation integer, status text, image bytea);
      CREATE TABLE pga_events (id uuid PRIMARY KEY);
      INSERT INTO organization VALUES ('canary');
      INSERT INTO team VALUES ('test','canary');
      INSERT INTO pga_projects VALUES ('${id}','test',0,'ready',pg_read_binary_file('canary.pga'));`);
      const started = new Date().toISOString();
      const images = inventory(
        JSON.parse(sql("SELECT json_agg(q) FROM (" + inventoryQuery + ") q")),
      );
      stage = "upload and verify the encrypted canary";
      const [object, digest] = run("bash", ["scripts/recovery.sh", "backup"], {
        RCLONE_CONFIG: isAbsolute(archive) ? undefined : RCLONE_CONFIG,
        PGARBOR_ARCHIVE: archive,
        PGARBOR_RECIPIENT: recipient,
      }).split(" ");
      return {
        kind: "pgarbor-archive-canary-v1",
        archive,
        object,
        digest,
        images,
        started,
        verified: new Date().toISOString(),
      };
    },
  );
  console.log(JSON.stringify(receipt));
} catch {
  console.error("Archive canary failed at step — " + stage);
  process.exitCode = 1;
}
