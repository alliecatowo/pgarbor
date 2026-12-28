// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Disposable OTLP fixture. Never print credentials or raw payloads.
import { createServer } from "node:http";
import { gunzipSync } from "node:zlib";
import { createHash } from "node:crypto";
import assert from "node:assert/strict";
const names = [
  "queued",
  "ready",
  "recent_failures",
  "retained_bytes",
  "oldest_seconds",
  "observed_seconds",
  "sql_runs",
  "sql_failures",
  "sql_disconnects",
  "sql_unpaired",
  "sql_p95_ms",
  "sql_statement",
  "sql_busy",
  "sql_stopped",
  "sql_unavailable",
  "paused_orgs",
  "owner_pauses",
  "operator_pauses",
  "owner_pauses_over_day",
]
  .map((n) => "pgarbor_" + n)
  .sort();
let available = false;
createServer(async (req, res) => {
  let stage = "request";
  try {
    assert.equal(req.url, "/v1/metrics");
    assert.equal(req.method, "POST");
    assert.equal(req.headers["content-encoding"], "gzip");
    assert.equal(req.headers["content-type"], "application/json");
    assert.equal(req.headers["dd-api-key"], "0123456789abcdef0123456789abcdef");
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const raw = gunzipSync(Buffer.concat(chunks));
    const id = createHash("sha256").update(raw).digest("hex");
    const { resourceMetrics } = JSON.parse(raw);
    stage = "resource";
    assert.equal(resourceMetrics.length, 1);
    const [{ resource, scopeMetrics }] = resourceMetrics;
    assert.deepEqual(
      Object.fromEntries(
        resource.attributes.map((a) => [a.key, a.value.stringValue]),
      ),
      {
        "service.name": "pgarbor",
        "service.instance.id": "pilot-test",
      },
    );
    const metrics = scopeMetrics.flatMap((s) => s.metrics);
    stage = "metric names";
    assert.deepEqual(metrics.map((m) => m.name).sort(), names);
    const values = {};
    for (const metric of metrics) {
      stage = "gauge";
      const points = metric.gauge.dataPoints;
      assert.equal(points.length, 1);
      assert.deepEqual(points[0].attributes ?? [], []);
      values[metric.name] = Number(points[0].asDouble ?? points[0].asInt);
      assert.ok(Number.isFinite(values[metric.name]));
    }
    const code = available ? 200 : 503;
    available = true;
    console.log(
      JSON.stringify({
        id,
        code,
        ready: values.pgarbor_ready,
        disconnected: values.pgarbor_sql_disconnects,
        unpaired: values.pgarbor_sql_unpaired,
        statement: values.pgarbor_sql_statement,
        busy: values.pgarbor_sql_busy,
        stopped: values.pgarbor_sql_stopped,
        unavailable: values.pgarbor_sql_unavailable,
        paused: values.pgarbor_paused_orgs,
        owners: values.pgarbor_owner_pauses,
        operators: values.pgarbor_operator_pauses,
        overdue: values.pgarbor_owner_pauses_over_day,
        p95: values.pgarbor_sql_p95_ms,
      }),
    );
    res.writeHead(code, { "Content-Type": "application/json" }).end("{}");
  } catch {
    console.log(JSON.stringify({ code: 400, stage }));
    res.writeHead(400).end();
  }
}).listen(8001);
