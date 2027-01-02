// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Download } from "lucide-react";
import { Verify } from "../install/verify";

const base = "https://github.com/alliecatowo/pgarbor";
const tag = "tools-v0.1.0-pre-alpha.5.1";
const assets = [
  {
    label: "Agent plugin",
    name: "pgarbor-agents.zip",
    bytes: 33586,
    sha256: "85ee3c16534b1853740c68908d2490fa433673e4659a94137045bf5ac3668407",
    step: "Extract the ZIP with hidden folders intact. Follow the included README to add the local marketplace in Codex or Claude Code. Requires Node.js 22.12+.",
  },
  {
    label: "VS Code",
    name: "pgarbor.vsix",
    bytes: 35232,
    sha256: "fa70c53e227560f414cb5c410ca0cc0f19b4087ca2e6a6e04cfb6b2ebe3511c3",
    step: "Choose Extensions → Install from VSIX in VS Code. Set pgarbor.binaryPath to the companion CLI in machine settings.",
  },
  {
    label: "Apple Silicon",
    name: "pgarbor-tools-darwin-arm64.tar.gz",
    bytes: 23455567,
    sha256: "94f6e1516730f9f1d00dba0bf66ebb2efbd2a479e8bce42ea5630654d342489e",
    step: "Extract into a fresh directory. Add the extracted pgarbor folder to PATH. This macOS development build is not notarized.",
  },
  {
    label: "Linux x64",
    name: "pgarbor-tools-linux-x64.tar.gz",
    bytes: 26166200,
    sha256: "7101b14a1cb524ec886f9ec3875d5a3249ccb96ed66a90bd51415d013a45ddf0",
    step: "Extract into a fresh directory and add the extracted pgarbor folder to PATH. Check for migration support with pgarbor migrate check --help.",
  },
];
export function Downloads() {
  const [asset, select] = useState(assets[0]);
  return (
    <section className="chapter-copy scroll-mt-24" id="downloads">
      <div className="min-w-0">
        <p className="kicker">Tools preview 1</p>
        <h2>Install your tools</h2>
        <p>
          Pair the plugin or extension with the companion CLI for your platform.
          The older standalone CLI lacks migration checks and the latest MCP
          setup options.
        </p>
        <p>
          Use disposable data. For other platforms build from the{" "}
          <a href={base + "/releases/tag/" + tag}>tagged source</a>.
        </p>
        <a href={base + "/blob/" + tag + "/packaging/editor-install.md"}>
          Installation guide →
        </a>
      </div>
      <div className="min-w-0 rounded-2xl border border-emerald-900/20 p-5">
        <div
          role="group"
          aria-label="Tool download"
          className="directory-controls !mt-0"
        >
          {assets.map((a) => (
            <button
              key={a.name}
              aria-pressed={a === asset}
              onClick={() => select(a)}
            >
              {a.label}
            </button>
          ))}
        </div>
        <a
          className="flex items-center gap-2 break-all"
          href={base + "/releases/download/" + tag + "/" + asset.name}
        >
          <Download aria-hidden size={18} className="shrink-0" />
          Download {asset.name}
        </a>
        <p className="mt-4">{asset.step}</p>
        <div className="border-t pt-5 [&_code]:break-all [&_label]:font-semibold [&_[role=status]]:my-3 [&_[role=status]]:flex [&_[role=status]]:gap-2 [&_svg]:shrink-0">
          <Verify key={asset.name} bytes={asset.bytes} sha256={asset.sha256} />
        </div>
      </div>
    </section>
  );
}
