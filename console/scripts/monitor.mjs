// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFile } from "node:fs/promises";
import { randomBytes } from "node:crypto";
import { execFileSync } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
import { Pool } from "pg";

export async function checkMonitoring({
  pool,
  container,
  port,
  docker,
  call,
  other,
  worker,
}) {
  const name = "pilot" + randomBytes(8).toString("hex");
  const password = randomBytes(24).toString("hex");
  const admin = randomBytes(24).toString("hex");
  await pool.query(await readFile("migrations/002-monitoring.sql", "utf8"));
  await pool.query(`CREATE ROLE observer LOGIN PASSWORD '${password}';
    GRANT SELECT ON public.pga_health TO observer`);
  const observer = new Pool({
    host: "127.0.0.1",
    port: Number(port),
    user: "observer",
    database: "postgres",
    password,
  });
  try {
    await assert.rejects(observer.query("SELECT image FROM pga_projects"), {
      code: "42501",
    });
    assert.equal(
      (await observer.query("SELECT ready FROM pga_health")).rows[0].ready,
      "2",
    );
  } finally {
    await observer.end();
  }
  const queued = await call(
    { name: "Delayed", template: "blank" },
    null,
    other.id,
  );
  assert.equal(queued.status, 202);
  await pool.query(
    "UPDATE pga_projects SET created_at=now()-interval '5 minutes' WHERE status='queued'",
  );
  const compose = (...args) =>
    execFileSync(
      "docker",
      ["compose", "-p", name, "-f", "ops/compose.yml", ...args],
      {
        encoding: "utf8",
        timeout: 180000,
        env: {
          ...process.env,
          PGARBOR_METRICS_DSN: `postgres://observer:${password}@control:5432/postgres?sslmode=disable`,
          PGARBOR_CONTROL_NETWORK: name,
          PGARBOR_GRAFANA_PORT: "0",
          GF_SECURITY_ADMIN_PASSWORD: admin,
        },
      },
    ).trim();
  docker("network", "create", "--internal", name);
  try {
    docker("network", "connect", "--alias", "control", name, container);
    compose("up", "-d", "--wait");
    const address = compose("port", "grafana", "3000");
    assert.match(address, /^127\.0\.0\.1:\d+$/);
    const get = async (path) => {
      const response = await fetch("http://" + address + "/api/" + path, {
        headers: {
          Authorization:
            "Basic " + Buffer.from("admin:" + admin).toString("base64"),
        },
        signal: AbortSignal.timeout(4000),
        redirect: "error",
      });
      if (!response.ok) throw Error("Grafana response " + response.status);
      return response.json();
    };
    const query = (path) =>
      get("datasources/proxy/uid/pgarbor/api/v1/" + path).then((r) => r.data);
    async function poll(test) {
      for (let retry = 0; ; retry++) {
        try {
          await test();
          return;
        } catch (e) {
          if (retry >= 50) throw e;
          await delay(1000);
        }
      }
    }
    await poll(async () => {
      const { dashboard } = await get("dashboards/uid/pgarbor-projects");
      assert.equal(dashboard.panels.length, 6);
      for (const panel of dashboard.panels) {
        const { result } = await query(
          "query?query=" + encodeURIComponent(panel.targets[0].expr),
        );
        assert.equal(result.length, 1);
        assert.ok(
          Object.keys(result[0].metric).every((k) =>
            ["__name__", "instance", "job"].includes(k),
          ),
        );
      }
      const { alerts } = await query("alerts");
      assert.deepEqual(
        alerts
          .filter((a) => a.state === "firing")
          .map((a) => a.labels.alertname)
          .sort(),
        ["ProjectProvisioningFailed", "ProjectQueueStalled"],
      );
    });
    worker("once");
    await poll(async () => {
      const { result } = await query("query?query=pgarbor_ready");
      assert.equal(result[0].value[1], "3");
      assert.ok(
        !(await query("alerts")).alerts.some(
          (a) => a.labels.alertname === "ProjectQueueStalled",
        ),
      );
    });
    compose("stop", "collector");
    const stale = async () =>
      (await query("alerts")).alerts.some(
        (a) =>
          a.labels.alertname === "ProjectMetricsStale" && a.state === "firing",
      );
    await poll(async () => assert.equal(await stale(), true));
    compose("start", "collector");
    await poll(async () => {
      assert.equal(await stale(), false);
      const { result } = await query("query?query=pgarbor_ready");
      assert.equal(result[0].value[1], "3");
    });
    console.log(
      "Read-only OTel collection, Grafana panels, Prometheus alerts and queue recovery passed",
    );
  } finally {
    try {
      compose("down", "-v", "--timeout", "5");
    } finally {
      docker("network", "disconnect", name, container);
      docker("network", "rm", name);
    }
  }
}
