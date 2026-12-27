// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createServer } from "node:http";

// Only mounted by the isolated monitor test. Fail the first notification
// for each alert to exercise Alertmanager's transient-error retry path.
const seen = new Set();
createServer(async (req, res) => {
  if (req.method !== "POST" || req.url !== "/alerts")
    return res.writeHead(404).end();
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  const body = JSON.parse(Buffer.concat(chunks).toString());
  const name = body.groupLabels.alertname;
  const code = seen.has(name) ? 200 : 503;
  seen.add(name);
  console.log(JSON.stringify({ code, body }));
  res.writeHead(code).end();
}).listen(8000);
