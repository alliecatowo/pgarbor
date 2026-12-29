// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const source = readFileSync(
  new URL("../runtime/pgarbor-health.yml", import.meta.url),
  "utf8",
);
const script = source.split("<<'JS'\n")[1].split("\n          JS")[0];
assert.match(source, /permissions: \{\}/);
assert.match(source, /github.event.repository.private/);
assert.match(source, /vars.PGARBOR_HEALTH_ENABLED == 'true'/);
assert.doesNotMatch(source, /uses:|github.token/);

// Feed the reviewed script a real scrape via stdin. Never pass an actual credential.
export function checkHealth(
  sample,
  { status = 200, required = "", alarm = false } = {},
) {
  const dir = mkdtempSync(join(tmpdir(), "pgarbor-health-"));
  try {
    const summary = join(dir, "summary.md");
    const fake = "pgam_" + "a".repeat(64);
    const mock = `
 import {readFileSync} from "node:fs";
 const sample=readFileSync(0,"utf8");
 let requests=0;
 globalThis.fetch=async (url,init)=>{
   requests++;
   if(url!=="https://pgarbor.vercel.app/api/free/metrics" ||
      init.headers.authorization!=="Bearer "+process.env.METRICS_TOKEN ||
      init.redirect!=="error" || !init.signal) process.exit(3);
   if(!Number(process.env.STATUS)) throw Error(process.env.METRICS_TOKEN);
   return new Response(sample,{status:Number(process.env.STATUS)});
 };
 `;
    const result = spawnSync(
      process.execPath,
      [
        "--input-type=module",
        "-e",
        mock + script + "\nif(requests!==1) process.exit(4);",
      ],
      {
        encoding: "utf8",
        timeout: 5000,
        input: sample,
        env: {
          METRICS_TOKEN: fake,
          GITHUB_STEP_SUMMARY: summary,
          STATUS: String(status),
          REQUIRE_BACKUP: required,
        },
      },
    );
    assert.equal(result.status, alarm ? 1 : 0);
    const report = readFileSync(summary, "utf8");
    assert.doesNotMatch(
      report + result.stdout + result.stderr,
      /pgam_|pgarbor_cloud_|sensitive|::warning::/,
    );
    if (alarm) assert.match(result.stderr, /::error::/);
    else assert.match(report, /No alert thresholds/);
    return report;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
