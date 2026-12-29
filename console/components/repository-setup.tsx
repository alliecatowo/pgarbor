// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Copy, Download } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

const command =
  "gh api 'repos/{owner}/{repo}' --jq '[.full_name, .id, .owner.id] | @tsv'";

export function RepositoryFields({ backup = false }: { backup?: boolean }) {
  const [repository, setRepository] = useState("");
  const [id, setId] = useState("");
  const [owner, setOwner] = useState("");
  const [message, notify] = useState("");
  const [copied, mark] = useState(false);
  return (
    <>
      <details className="min-w-0 rounded-lg bg-muted p-3 text-sm">
        <summary className="cursor-pointer font-medium">
          Fill from GitHub CLI
        </summary>
        <p className="my-2">
          Run in your repository and paste the single output line into the
          repository field. Check all three values before connecting. Never
          paste a token.
        </p>
        <code className="block break-all select-all text-xs mb-2">
          {command}
        </code>
        <Button
          type="button"
          size="sm"
          variant="outline"
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(command);
              mark(true);
            } catch {
              notify("Select and copy the command manually.");
            }
          }}
        >
          <Copy />
          {copied ? "Copied" : "Copy lookup command"}
        </Button>
      </details>
      <label>
        {backup ? "Backup repository" : "Repository"}
        <Input
          required
          name="repository"
          value={repository}
          onChange={(e) => {
            setRepository(e.target.value);
            notify("");
            setId("");
            setOwner("");
          }}
          onPaste={(e) => {
            const raw = e.clipboardData.getData("text/plain").trim();
            if (!/\s/.test(raw)) return;
            e.preventDefault();
            const match =
              /^([a-zA-Z0-9-]{1,39}\/[a-zA-Z0-9_.-]{1,100})[ \t]+([1-9]\d{0,19})[ \t]+([1-9]\d{0,19})$/.exec(
                raw,
              );
            if (!match || [".", ".."].includes(match[1].split("/")[1])) {
              setRepository("");
              setId("");
              setOwner("");
              notify(
                "Paste one repository name and two numeric IDs on a single line.",
              );
              return;
            }
            setRepository(match[1]);
            setId(match[2]);
            setOwner(match[3]);
            notify("Repository and IDs filled. Verify them before connecting.");
          }}
          placeholder="owner/repository"
          maxLength={140}
        />
      </label>
      {message && (
        <p role="status" className="text-xs">
          {message}
        </p>
      )}
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
        <label>
          {backup ? "Backup repository ID" : "Repository ID"}
          <Input
            value={id}
            onChange={(e) => setId(e.target.value)}
            required
            name="repository_id"
            pattern="[1-9][0-9]{0,19}"
            inputMode="numeric"
          />
        </label>
        <label>
          {backup ? "Backup owner ID" : "Owner ID"}
          <Input
            value={owner}
            onChange={(e) => setOwner(e.target.value)}
            required
            name="repository_owner_id"
            pattern="[1-9][0-9]{0,19}"
            inputMode="numeric"
          />
        </label>
      </div>
    </>
  );
}

type Access = { previews: number; preview_checks: number; queries: number };
export function WorkflowSetup({
  access,
  health = false,
}: {
  access?: Access;
  health?: boolean;
}) {
  const [imports, include] = useState(false);
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");
  const files: string[] = [];
  if (health) files.push("health");
  else if (!access) files.push("backup");
  else {
    if (access.previews) {
      files.push("preview-event", "preview");
      if (access.preview_checks) files.push("check");
      if (imports) files.push("import");
    }
    if (access.queries) files.push("cloud");
  }
  const filename = "pgarbor-" + files.join("-") + ".patch";
  async function download() {
    lock(true);
    fail("");
    try {
      const response = await fetch("/runtime/workflows.json", {
        credentials: "omit",
        redirect: "error",
      });
      if (!response.ok) throw Error();
      const bundle = await response.json();
      const patch = files
        .map((key) => {
          const path = ".github/workflows/pgarbor-" + key + ".yml";
          const text = bundle[key];
          if (
            typeof text !== "string" ||
            !text.endsWith("\n") ||
            !text.startsWith("# SPDX-License-Identifier:")
          )
            throw Error();
          const lines = text.slice(0, -1).split("\n");
          return [
            "diff --git a/" + path + " b/" + path,
            "new file mode 100644",
            "--- /dev/null",
            "+++ b/" + path,
            "@@ -0,0 +1," + lines.length + " @@",
            ...lines.map((line) => "+" + line),
            "",
          ].join("\n");
        })
        .join("");
      const link = document.createElement("a");
      link.href = URL.createObjectURL(
        new Blob([patch], { type: "text/plain;charset=utf-8" }),
      );
      link.download = filename;
      link.click();
      setTimeout(() => URL.revokeObjectURL(link.href), 30000);
    } catch {
      fail("Could not load workflow files. Refresh and try again.");
    } finally {
      lock(false);
    }
  }
  return (
    <details className="min-w-0 rounded-lg bg-muted p-3 text-sm">
      <summary className="cursor-pointer font-medium">
        {health ? "Install GitHub health checks" : "Install workflows"}
      </summary>
      <div className="grid min-w-0 gap-3 mt-2">
        {health ? (
          <p>
            Use a private repository. Protect main and restrict the
            pgarbor-monitor environment to main. Store a dedicated monitoring
            token as the environment secret{" "}
            <code className="break-all">PGARBOR_METRICS_TOKEN</code>. Test
            manually before enabling the ten-minute schedule. Actions charges
            may apply.
          </p>
        ) : (
          <p>
            Protect main and restrict the pgarbor-cloud environment to main
            before enabling Actions. Review these new files in a pull request.
          </p>
        )}
        {!!access?.previews && (
          <label className="flex gap-2 items-start">
            <input
              type="checkbox"
              className="mt-1"
              checked={imports}
              disabled={busy}
              onChange={(e) => include(e.target.checked)}
            />
            Include manual migration imports. This lets a workflow read and send
            selected PR files to PGArbor.
          </label>
        )}
        <ul className="font-mono text-xs break-all">
          {files.map((k) => (
            <li key={k}>pgarbor-{k}.yml</li>
          ))}
        </ul>
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={busy}
          onClick={download}
        >
          <Download />
          Download Git patch
        </Button>
        {error && <p role="alert">{error}</p>}
        <p>
          Move the patch to your repository root. Inspect it, then run these
          commands on a new branch. If a file already exists, compare it
          manually.
        </p>
        <code className="break-all text-xs whitespace-pre-wrap select-all">
          git apply --check {filename}
          {"\n"}git apply {filename}
        </code>
        <p>
          Commit only the workflow files. The patch contains no connection ID.
          Finish configuration after merging to main.
        </p>
      </div>
    </details>
  );
}
