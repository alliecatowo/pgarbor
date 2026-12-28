// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createServer } from "node:http";
import { readFileSync } from "node:fs";
import { gunzipSync } from "node:zlib";
import { createHash } from "node:crypto";
import assert from "node:assert/strict";

const sample = readFileSync("/metrics", "utf8");
const expected = Object.fromEntries(
  sample
    .split("\n")
    .filter((line) => line.startsWith("pgarbor_cloud_"))
    .map((line) => line.split(" ")),
);
let first;
createServer(async (req, res) => {
  let stage = "headers";
  try {
    if (req.url === "/api/free/metrics") {
      assert.equal(req.method, "GET");
      assert.equal(req.headers.authorization, "Bearer pgam_" + "a".repeat(64));
      assert.equal(req.headers["dd-api-key"], undefined);
      res.writeHead(200, { "Content-Type": "text/plain; version=0.0.4" });
      return res.end(
        sample.replace(
          "pgarbor_cloud_daily_limit 120",
          'pgarbor_cloud_daily_limit{owner="sensitive"} 120',
        ) +
          "# TYPE pgarbor_cloud_unapproved gauge\npgarbor_cloud_unapproved 1\n# TYPE other gauge\nother 1\n",
      );
    }
    assert.equal(req.url, "/v1/metrics");
    assert.equal(req.method, "POST");
    assert.equal(req.headers.authorization, undefined);
    assert.equal(req.headers["dd-api-key"], "b".repeat(32));
    assert.equal(req.headers["content-encoding"], "gzip");
    assert.equal(req.headers["content-type"], "application/json");
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const raw = gunzipSync(Buffer.concat(chunks));
    stage = "redaction";
    assert.doesNotMatch(
      raw.toString(),
      /sensitive|Private|pgam_|bbbbbbbbbbbbbbbb|unapproved/,
    );
    const { resourceMetrics } = JSON.parse(raw);
    assert.equal(resourceMetrics.length, 1);
    const [{ resource, scopeMetrics }] = resourceMetrics;
    stage = "resource attributes";
    assert.deepEqual(
      Object.fromEntries(
        resource.attributes.map((a) => [a.key, a.value.stringValue]),
      ),
      {
        "service.name": "pgarbor-cloud",
        "service.instance.id": "test-project",
      },
    );
    stage = "names";
    const metrics = scopeMetrics.flatMap((s) => s.metrics);
    assert.deepEqual(
      metrics.map((m) => m.name).sort(),
      Object.keys(expected).sort(),
    );
    for (const metric of metrics) {
      stage = "gauge " + metric.name;
      assert.equal(metric.gauge.dataPoints.length, 1);
      const [point] = metric.gauge.dataPoints;
      assert.deepEqual(point.attributes ?? [], []);
      assert.equal(
        Number(point.asDouble ?? point.asInt),
        Number(expected[metric.name]),
      );
    }
    const id = createHash("sha256").update(raw).digest("hex");
    if (!first) {
      first = id;
      console.log("rejected once");
      return res.writeHead(503).end();
    }
    if (first === id) console.log("retry verified " + metrics.length);
    res.writeHead(200, { "Content-Type": "application/json" }).end("{}");
  } catch {
    console.log("failed " + stage);
    res.writeHead(400).end();
  }
}).listen(8000);
