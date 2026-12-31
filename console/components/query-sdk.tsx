// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { CodeXml, Copy, Download, Play } from "lucide-react";
import {
  examples,
  parseBindings,
  sdkSource,
  type Bindings,
  type Language,
  type ExpectedGrant,
} from "@/lib/sdk-source";
import ResultView, { type Result } from "./result-view";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

export default function QuerySdk({
  sql,
  branch,
  preview,
  owner,
  disabled,
  test,
}: {
  sql: string;
  branch: string;
  owner: string;
  preview?: string;
  disabled: boolean;
  test: (
    params: Bindings,
  ) => Promise<{ results?: Result[]; error?: string; remaining: number }>;
}) {
  const [open, toggle] = useState(false);
  const [language, choose] = useState<Language>("node");
  const [input, edit] = useState("");
  const [busy, lock] = useState(false);
  const [message, report] = useState("");
  const [error, fail] = useState("");
  const [result, show] = useState<Result>();
  const [copied, mark] = useState(false);
  const [connections, list] =
    useState<(ExpectedGrant & { expires: number })[]>();
  const [id, select] = useState("");
  const [loading, loadingGrants] = useState(false);
  const [issue, explain] = useState("");
  const grant = connections?.find((g) => g.id === id);
  function resetGrants() {
    select("");
    mark(false);
    list(undefined);
    explain("");
  }
  async function findConnections() {
    if (loading) return;
    loadingGrants(true);
    explain("");
    mark(false);
    select("");
    list([]);
    try {
      const url = preview
        ? "/api/free/previews/access?id=" + encodeURIComponent(preview)
        : "/api/free/sql/access";
      const res = await fetch(url, {
        headers: { "x-workspace-owner": owner },
        cache: "no-store",
        signal: AbortSignal.timeout(15000),
      });
      if (!res.ok) throw Error();
      const data = await res.json();
      const keys = data.keys as {
        id: string;
        expires: number;
        writable: number;
        branch_name: string | null;
        vercel?: object;
      }[];
      list(
        keys
          .filter((k) => k.branch_name === null || k.branch_name === branch)
          .map((k) => ({
            id: k.id,
            expires: k.expires,
            writable: Boolean(k.writable),
            target: preview ? "preview" : "project",
            branch: k.branch_name,
            vercel: Boolean(k.vercel),
          })),
      );
    } catch {
      explain(
        "Could not check connections. Refresh the list or sign in again.",
      );
    } finally {
      loadingGrants(false);
    }
  }
  let source = "",
    invalid = "";
  let params: Bindings;
  if (open) {
    try {
      params = parseBindings(input);
      if (sql.length > 8192 || !sql.isWellFormed() || sql.includes("\0"))
        invalid = "Use valid SQL text up to 8,192 characters.";
      else if (
        new TextEncoder().encode(JSON.stringify({ sql, branch, params }))
          .length > 32000
      )
        invalid = "Shorten the SQL or parameters to fit the request limit.";
      else if (!connections || grant)
        source = sdkSource(language, branch, sql, params, grant);
    } catch {
      invalid =
        'Enter a JSON array of up to 128 strings or nulls, such as ["41", null].';
    }
  }
  function clear() {
    show(undefined);
    fail("");
    report("");
    mark(false);
  }
  async function run() {
    if (invalid || busy) return;
    lock(true);
    clear();
    try {
      const data = await test(params);
      if (data.error) throw Error(data.error);
      const last = data.results?.at(-1);
      show(last);
      report(
        "Changes discarded · " +
          data.remaining +
          " requests left" +
          (last
            ? " · " +
              last.tag +
              " · " +
              last.rows.length +
              " of " +
              last.total +
              " rows"
            : ""),
      );
    } catch (e) {
      fail(
        e instanceof Error && !(e instanceof TypeError)
          ? e.message
          : "Could not reach Cloud SQL. Check your connection.",
      );
    } finally {
      lock(false);
    }
  }
  return (
    <>
      <Button
        size="sm"
        variant="outline"
        disabled={disabled || !sql.trim()}
        onClick={() => toggle(true)}
      >
        <CodeXml />
        Use in app
      </Button>
      <Dialog
        open={open}
        onOpenChange={(value) => {
          if (busy || loading) return;
          toggle(value);
          if (!value) {
            resetGrants();
            edit("");
            clear();
          }
        }}
      >
        <DialogContent
          className="max-h-[90dvh] grid-cols-1 overflow-auto sm:max-w-2xl"
          showCloseButton={!busy && !loading}
        >
          <DialogHeader>
            <DialogTitle>Use in app</DialogTitle>
            <DialogDescription className="break-all">
              Full draft on {preview ? "preview" : "project"} branch {branch}.
              Each test uses one Cloud SQL request and discards writes. Only the
              last result is shown.
            </DialogDescription>
          </DialogHeader>
          <pre className="max-h-32 overflow-auto rounded-md bg-muted p-3 text-xs">
            {sql}
          </pre>
          <label className="grid gap-1 text-sm font-medium">
            Parameters (JSON)
            <textarea
              disabled={busy}
              value={input}
              onChange={(e) => {
                edit(e.target.value);
                clear();
              }}
              className="rounded-md border p-2 text-sm font-mono"
              spellCheck={false}
              placeholder={'["41", null]'}
            />
          </label>
          <p className="text-xs">
            Use $1, $2 and so on for values in one statement. Enter numbers as
            strings. Leave blank for a static batch. Closing clears these
            inputs.
          </p>
          {invalid && <p role="alert">{invalid}</p>}
          <div>
            <Button disabled={!!invalid || busy || loading} onClick={run}>
              <Play />
              {busy ? "Testing…" : "Test query"}
            </Button>
          </div>
          {error && (
            <p className="break-all text-destructive" role="alert">
              {error}
            </p>
          )}
          {message && <p role="status">{message}</p>}
          {result && result.columns.length > 0 && (
            <div className="max-h-60 overflow-auto">
              <ResultView result={result} />
            </div>
          )}
          <section
            className="grid min-w-0 gap-2 rounded-lg border p-3 text-sm"
            aria-label="App connection"
          >
            <strong>Connection check</strong>
            <p>
              Have the example check your server’s credential before sending
              SQL. Testing above uses your console session.
            </p>
            <div className="flex flex-wrap gap-2">
              <Button
                size="sm"
                variant="outline"
                disabled={loading || busy}
                onClick={() => void findConnections()}
              >
                {loading
                  ? "Checking…"
                  : connections
                    ? "Refresh connections"
                    : "Choose app connection"}
              </Button>
              {connections && (
                <Button
                  size="sm"
                  variant="ghost"
                  disabled={loading || busy}
                  onClick={resetGrants}
                >
                  Use generic example
                </Button>
              )}
            </div>
            {issue && <p role="alert">{issue}</p>}
            {connections &&
              !loading &&
              !issue &&
              (connections.length ? (
                <label className="grid min-w-0 gap-1">
                  Matching connections
                  <select
                    className="min-w-0 w-full rounded-md border p-2"
                    value={id}
                    onChange={(e) => {
                      const next = connections.find(
                        (g) => g.id === e.target.value,
                      );
                      select(e.target.value);
                      mark(false);
                      if (next?.vercel) choose("vercel");
                      else if (language === "vercel") choose("node");
                    }}
                  >
                    <option value="">Select a grant for {branch}</option>
                    {connections.map((g) => (
                      <option key={g.id} value={g.id}>
                        {g.id.slice(0, 8)} · {g.vercel ? "Vercel" : "Token"} ·{" "}
                        {g.branch ?? "All branches"} ·{" "}
                        {g.writable ? "Can save" : "Discard only"}
                      </option>
                    ))}
                  </select>
                </label>
              ) : (
                <p className="break-words">
                  No matching connection for <b>{branch}</b>. Return to Projects
                  and choose{" "}
                  {preview ? "Connect preview app" : "Connect an app"} to grant
                  access.
                </p>
              ))}
            {grant && (
              <div className="grid gap-1 text-xs">
                <code className="break-all">{grant.id}</code>
                <p>
                  Expires {new Date(grant.expires * 1000).toLocaleString()}. The
                  example verifies the ID, target, branch access and save
                  permission, then reads the verified revision. Changes are
                  discarded.
                </p>
              </div>
            )}
          </section>
          <label className="grid gap-1 text-sm font-medium">
            Server SDK
            <select
              className="min-w-0 rounded-md border p-2"
              value={language}
              onChange={(e) => {
                choose(e.target.value as Language);
                mark(false);
              }}
            >
              {Object.entries(examples).map(([k, [label]]) => (
                <option
                  key={k}
                  value={k}
                  disabled={!!grant && grant.vercel !== (k === "vercel")}
                >
                  {label}
                </option>
              ))}
            </select>
          </label>
          <p className="text-sm">
            <a
              className="underline"
              href="/docs/cloud-sdks/"
              target="_blank"
              rel="noopener noreferrer"
            >
              Install the SDK
            </a>{" "}
            and{" "}
            {language === "vercel"
              ? grant
                ? "@vercel/oidc. Call queryBranch in a server function. This example includes the selected audience."
                : "@vercel/oidc. Set PGARBOR_AUDIENCE and call queryBranch in a server function."
              : "set PGARBOR_SQL_TOKEN on your server."}{" "}
            Use a {preview ? "preview" : "project"} credential for the correct
            database. The example includes your SQL and parameter values. Remove
            secrets before sharing.
          </p>
          {source && (
            <>
              <pre
                aria-label="Server example"
                className="max-h-52 overflow-auto rounded-md bg-slate-950 p-3 text-xs text-white select-all"
              >
                {source}
              </pre>
              <div className="flex flex-wrap gap-2">
                <Button
                  size="sm"
                  variant="outline"
                  onClick={async () => {
                    try {
                      await navigator.clipboard.writeText(source);
                      mark(true);
                    } catch {
                      fail("Select the example and copy it manually.");
                    }
                  }}
                >
                  <Copy />
                  {copied ? "Copied" : "Copy code"}
                </Button>
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => {
                    const link = document.createElement("a");
                    link.download = examples[language][1];
                    link.href = URL.createObjectURL(
                      new Blob([source], { type: "text/plain;charset=utf-8" }),
                    );
                    link.click();
                    setTimeout(() => URL.revokeObjectURL(link.href), 30000);
                  }}
                >
                  <Download />
                  Download code
                </Button>
              </div>
            </>
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}
