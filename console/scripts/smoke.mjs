// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Run the built public sandbox on a fresh loopback port. Never reuse a dev server.
import { execFile } from "node:child_process";
import { once } from "node:events";
import { createServer } from "node:http";
import { promisify } from "node:util";
import next from "next";

const server = createServer();
server.listen(0, "127.0.0.1");
await once(server, "listening");
const port = server.address().port;
const app = next({ dev: false, hostname: "127.0.0.1", port });
try {
  const handle = app.getRequestHandler();
  await app.prepare();
  server.on("request", (req, res) => handle(req, res));
  const response = await fetch(
    "http://127.0.0.1:" + port + "/api/stripe/sandbox",
    { method: "POST" },
  );
  if (response.status !== 404)
    throw Error("Unexpected sandbox receiver on the public site");
  const outputs = await Promise.all(
    ["playground", "migration", "browser", "files"].map(async (script) => {
      const { stdout } = await promisify(execFile)(
        process.execPath,
        ["scripts/" + script + ".mjs", "http://127.0.0.1:" + port],
        { timeout: 180000 },
      );
      return stdout.trim();
    }),
  );
  for (const out of outputs) console.log(out);
} catch (error) {
  console.error(error);
  process.exitCode = 1;
} finally {
  server.close();
  server.closeAllConnections();
  await app.close();
}
