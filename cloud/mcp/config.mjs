// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { fileURLToPath } from "node:url";
import { z } from "zod";
const [host, id] = process.argv.slice(2);
if (
  process.argv.length !== 4 ||
  !["codex", "claude"].includes(host) ||
  !z.uuid().safeParse(id).success
) {
  console.error(
    "Expected codex or claude followed by the grant ID from Verify connection.",
  );
  process.exit(1);
}
const command = process.execPath;
const args = [fileURLToPath(new URL("./server.mjs", import.meta.url)), id];
if (host === "codex") {
  console.log("[mcp_servers.pgarbor_cloud]");
  console.log("command = " + JSON.stringify(command));
  console.log("args = " + JSON.stringify(args));
  console.log('env_vars = ["PGARBOR_MCP_TOKEN"]');
  console.log("tool_timeout_sec = 50");
} else {
  console.log(
    JSON.stringify(
      {
        mcpServers: {
          pgarbor_cloud: {
            command,
            args,
            env: { PGARBOR_MCP_TOKEN: "${PGARBOR_MCP_TOKEN}" },
          },
        },
      },
      null,
      2,
    ),
  );
}
