// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Snippet } from "../interactions";

const clients = [
  ["Codex", "codex", "~/.codex/config.toml"],
  ["Claude Code", "claude", ".mcp.json"],
  ["Cursor", "cursor", "~/.cursor/mcp.json"],
  ["VS Code", "vscode", ".vscode/mcp.json"],
  ["Windsurf", "windsurf", "~/.codeium/windsurf/mcp_config.json"],
];

export function Setup() {
  const [index, select] = useState(0);
  const [client, key, path] = clients[index];
  return (
    <div className="min-w-0">
      <div className="directory-controls" role="group" aria-label="MCP client">
        {clients.map(([name], i) => (
          <button
            key={name}
            type="button"
            aria-pressed={index === i}
            onClick={() => select(i)}
          >
            {name}
          </button>
        ))}
      </div>
      <div aria-live="polite" aria-atomic="true">
        <Snippet
          key={key}
          language="sh"
          text={`pgarbor mcp review.pga --read-only --setup ${key}`}
        />
        <p className="mt-4">
          This prints a config for {client}. Check the absolute file path and{" "}
          <code>--read-only</code> flag. Merge the entry into{" "}
          <code>{path}</code> and restart {client}.
        </p>
        <p>
          {path.startsWith("~")
            ? "This config applies across projects. Remove the entry when you finish."
            : "Keep this project config local. It contains paths specific to your machine."}
        </p>
      </div>
    </div>
  );
}
