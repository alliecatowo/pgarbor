// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import init, { exec, version } from "./demo/pkg/pgarbor_wasm.js";

function checked(json) {
  const reply = JSON.parse(json);
  if (!reply.ok) throw Error("SQL failed");
  return reply.results;
}

async function measure() {
  const response = await fetch(
    new URL("./demo/pkg/pgarbor_wasm_bg.wasm", import.meta.url),
  );
  if (!response.ok) throw Error("Unavailable engine");
  const bytes = await response.arrayBuffer();
  const hash = await crypto.subtle.digest("SHA-256", bytes);
  await init({ module_or_path: bytes });
  const report = {
    format: "pgarbor-browser-v1",
    engine: version(),
    wasmSha256: Array.from(new Uint8Array(hash), (n) =>
      n.toString(16).padStart(2, "0"),
    ).join(""),
    startedAt: new Date().toISOString(),
    warmupBatches: 4,
    batchSize: 5,
    samples: 30,
    setup: [],
    results: [],
  };
  function setup(sql) {
    checked(exec(sql));
    report.setup.push(sql);
  }
  setup("CREATE TABLE orders (id int PRIMARY KEY, units int)");
  let previous = 0;
  for (const rows of [100, 1000]) {
    const values = Array.from({ length: rows - previous }, (_, index) => {
      const id = previous + index + 1;
      return "(" + id + "," + (id % 10) + ")";
    });
    setup("INSERT INTO orders VALUES " + values.join(","));
    previous = rows;
    for (const [name, sql, expected] of [
      ["Point lookup", "SELECT units FROM orders WHERE id = 47", 7],
      ["Sum all units", "SELECT SUM(units) FROM orders", rows * 4.5],
      [
        "Count large orders",
        "SELECT COUNT(*) FROM orders WHERE units >= 8",
        rows / 5,
      ],
    ]) {
      self.postMessage({ progress: name + " · " + rows + " rows" });
      const samplesMs = [];
      for (let i = -report.warmupBatches; i < report.samples; i++) {
        const replies = new Array(report.batchSize);
        const start = performance.now();
        for (let j = 0; j < report.batchSize; j++) replies[j] = exec(sql);
        const elapsed = performance.now() - start;
        for (const reply of replies) {
          const results = checked(reply);
          if (
            results.length !== 1 ||
            JSON.stringify(results[0].rows) !==
              JSON.stringify([[String(expected)]])
          )
            throw Error("Incorrect result");
        }
        if (i >= 0) samplesMs.push(elapsed / report.batchSize);
      }
      const sorted = [...samplesMs].sort((a, b) => a - b);
      report.results.push({
        name,
        rows,
        sql,
        expected,
        samplesMs,
        medianMs: (sorted[14] + sorted[15]) / 2,
        p95Ms: sorted[28],
      });
    }
  }
  return report;
}
self.onmessage = async () => {
  try {
    self.postMessage({ report: await measure() });
  } catch {
    self.postMessage({ error: true });
  }
};
