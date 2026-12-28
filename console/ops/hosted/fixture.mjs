// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createServer } from "node:http";
let attempts = 0;
createServer(async (req, res) => {
  if (
    req.url === "/api/free/metrics" &&
    req.headers.authorization === "Bearer sample-only"
  ) {
    res.writeHead(200, { "content-type": "text/plain; version=0.0.4" });
    if (process.env.BACKUP_TEST === "1")
      return res.end(
        "pgarbor_cloud_backup_stalled " + (attempts < 2 ? 1 : 0) + "\n",
      );
    return res.end("pgarbor_cloud_failed_15m " + (attempts < 2 ? 5 : 0) + "\n");
  }
  if (req.method !== "POST" || req.url !== "/alerts")
    return res.writeHead(404).end();
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  const body = JSON.parse(Buffer.concat(chunks).toString());
  const code = ++attempts === 1 ? 503 : 200;
  console.log(JSON.stringify({ code, body }));
  res.writeHead(code).end("ok");
}).listen(8000);
