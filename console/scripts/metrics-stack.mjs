// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import assert from "node:assert/strict";
export async function check(token, valid = true) {
  const dir = mkdtempSync(tmpdir() + "/pgarbor-");
  const password = randomBytes(24).toString("hex");
  const project = "pgarbor-test-" + randomBytes(6).toString("hex");
  const env = {
    ...process.env,
    PGARBOR_METRICS_UID: String(process.getuid()),
    PGARBOR_METRICS_FILE: dir + "/key",
    GF_SECURITY_ADMIN_PASSWORD: password,
    PGARBOR_METRICS_PORT: "3039",
  };
  const compose = (...args) =>
    execFileSync(
      "docker",
      [
        "compose",
        "-p",
        project,
        "-f",
        fileURLToPath(new URL("../ops/hosted/compose.yml", import.meta.url)),
        ...args,
      ],
      { env, stdio: "pipe" },
    );
  try {
    writeFileSync(env.PGARBOR_METRICS_FILE, token, { mode: 0o600 });
    compose("up", "-d");
    const grafana = async (path) => {
      const res = await fetch("http://127.0.0.1:3039/api/" + path, {
        headers: {
          authorization:
            "Basic " + Buffer.from("admin:" + password).toString("base64"),
        },
        signal: AbortSignal.timeout(4000),
      });
      if (!res.ok) throw Error("Grafana returned " + res.status);
      return res.json();
    };
    const proxy = (path) =>
      grafana("datasources/proxy/uid/pgarbor/api/v1/" + path);
    for (let i = 0; i < 50; i++) {
      await sleep(2000);
      try {
        const status = await proxy("query?query=up");
        if (status.data.result[0]?.value[1] === String(Number(valid))) break;
      } catch {}
      if (i === 49) throw Error("Expected scrape state was not reached");
    }
    const { dashboard } = await grafana("dashboards/uid/pgarbor-cloud");
    assert.equal(dashboard.panels.length, 16);
    for (const panel of dashboard.panels)
      for (const target of panel.targets) {
        const { data } = await proxy(
          "query?query=" + encodeURIComponent(target.expr),
        );
        if (valid && target.expr.includes("backup_expiry_seconds"))
          assert.equal(data.result.length, 0);
        else if (valid && !target.expr.includes("compute_p95"))
          assert.equal(data.result.length, 1, panel.title);
      }
    assert.equal((await proxy("rules")).data.groups[0].rules.length, 11);
    console.log(
      "Grafana loaded all sixteen panels and eleven rules. Scrape up =",
      Number(valid),
    );
  } finally {
    try {
      compose("down", "-v");
    } finally {
      rmSync(dir, { force: true, recursive: true });
    }
  }
}
