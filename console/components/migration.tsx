// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { startWorker } from "@/lib/browser-engine";
import { PinLinks, type ReviewOrigin } from "./review-origin";
import type { Branch } from "./snapshots";
import { useEffect, useRef, useState } from "react";
import { Download, GitBranch, Play, Upload } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";
import Editor from "./editor";
import SchemaReview, { changes, type Inspection } from "./schema-review";
import ResultView, { type Result } from "./result-view";

export type Preview = {
  directory: Branch[];
  active: string;
  schema: string[][];
  results: Result[];
  ms: string;
};
function Results({ results }: { results: Result[] }) {
  const statements = results.flatMap((r, i) => (r.columns?.length ? [i] : []));
  const [index, setIndex] = useState(statements.at(-1));
  if (index === undefined) return null;
  const result = results[index];
  return (
    <div className="min-w-0 overflow-hidden rounded-lg border">
      <div className="flex items-center flex-wrap gap-2 p-2 bg-muted/30">
        <select
          className="min-w-0 max-w-full"
          aria-label="Preview statement"
          value={index}
          onChange={(e) => setIndex(Number(e.target.value))}
        >
          {statements.map((i) => (
            <option key={i} value={i}>
              {i + 1} · {results[i].tag}
            </option>
          ))}
        </select>
        <span className="text-xs ml-auto text-muted-foreground">
          {result.rows.length} of {result.total} rows
        </span>
      </div>
      <div className="max-h-60 overflow-auto">
        <ResultView key={index} result={result} />
      </div>
    </div>
  );
}
export default function Migration({
  origin,
  image,
  base,
  initial,
  catalog,
  branches,
  cancel,
  keep,
}: {
  origin?: ReviewOrigin;
  image: ArrayBuffer;
  base: string;
  initial: string;
  catalog: Record<string, string[]>;
  branches: string[];
  cancel: () => void;
  keep: (worker: Worker, preview: Preview, sql: string) => void;
}) {
  const pinned = origin?.pins.find((p) => p.migration)?.migration;
  const [sql, edit] = useState(initial);
  const [name, rename] = useState(() => {
    let n = 1;
    while (branches.includes("migration-" + n)) n++;
    return "migration-" + n;
  });
  const [error, fail] = useState("");
  const [compareRows, setCompareRows] = useState(true);
  const [busy, working] = useState(false);
  const [done, finish] = useState<{
    preview: Preview;
    diff: ReturnType<typeof changes>;
    version: string;
    impact: Inspection["impact"];
  } | null>(null);
  const form = useRef<HTMLFormElement>(null);
  const current = useRef<Worker | null>(null);
  const timer = useRef<number | undefined>(undefined);
  function discard() {
    clearTimeout(timer.current);
    current.current?.terminate();
    current.current = null;
  }
  useEffect(() => discard, []);
  function reset() {
    discard();
    finish(null);
    working(false);
    fail("");
  }
  function start() {
    if (busy || done || current.current) return;
    if (branches.includes(name)) return fail("That branch already exists.");
    if (!sql.trim()) return fail("Choose a SQL file or enter a migration.");
    fail("");
    working(true);
    const w = new Worker("/runtime/engine.js", { type: "module" });
    current.current = w;
    function reject(message: string) {
      if (current.current !== w) return;
      discard();
      working(false);
      fail(message);
    }
    w.onerror = () => reject("The preview engine stopped.");
    timer.current = window.setTimeout(
      () => reject("The preview exceeded 30 seconds."),
      30000,
    );
    let phase = "opening";
    let before: Inspection;
    w.onmessage = ({ data: d }) => {
      if (current.current !== w) return;
      if (d.error) return reject(d.error);
      if (d.txn !== "I")
        return reject(
          "End the transaction with COMMIT or ROLLBACK before keeping a preview.",
        );
      if (!d.schema) return reject("Could not read the public schema.");
      if (phase === "opening") {
        phase = "base";
        w.postMessage({
          branch: base,
          inspect: true,
          rowPhase: compareRows && "before",
        });
      } else if (phase === "base") {
        if (d.active !== base)
          return reject("Could not open the source branch.");
        if (!d.inspection)
          return reject("Could not inspect the source schema.");
        before = d.inspection;
        phase = "fork";
        w.postMessage({ fork: name });
      } else if (phase === "fork") {
        if (d.active !== name)
          return reject("Could not create the preview branch.");
        phase = "run";
        w.postMessage({ sql, inspect: true, rowPhase: compareRows && "after" });
      } else {
        if (d.active !== name) return reject("Unexpected branch change.");
        clearTimeout(timer.current);
        working(false);
        if (!d.inspection)
          return reject("Could not inspect the preview schema.");
        if (compareRows && !d.inspection.impact)
          return reject("Reload the console to enable row comparison.");
        finish({
          impact: d.inspection.impact,
          preview: d,
          diff: changes(before, d.inspection),
          version: before.version,
        });
      }
    };
    startWorker(w, { image });
  }
  return (
    <Dialog
      open
      onOpenChange={(v) => {
        if (!v) cancel();
      }}
    >
      <DialogContent className="sm:max-w-2xl max-h-[90dvh] overflow-y-auto grid-cols-[minmax(0,1fr)]">
        <DialogHeader>
          <DialogTitle>Preview migration</DialogTitle>
          <DialogDescription>
            Test SQL on a disposable copy of <b className="break-all">{base}</b>
            . Keep the new branch or discard it. Your source branch stays
            unchanged.
          </DialogDescription>
        </DialogHeader>
        {origin && (
          <div className="min-w-0 rounded-lg border p-3 text-sm">
            <strong role="status">
              {origin.migration === undefined
                ? "No SQL attached"
                : sql === origin.migration
                  ? pinned
                    ? "Matches pinned SQL"
                    : "Matches unverified attachment"
                  : pinned
                    ? "SQL differs from pinned file"
                    : "SQL differs from unverified attachment"}
            </strong>
            <details className="text-xs space-y-2">
              <summary className="cursor-pointer">
                Original review · {origin.pins.length}{" "}
                {origin.pins.length === 1 ? "pull request" : "pull requests"}
              </summary>
              <PinLinks pins={origin.pins} />
              {pinned && <p className="break-all font-mono">{pinned.path}</p>}
              <p>
                These commits were checked when you opened the review. Your
                workspace may have changed since then.
              </p>
              <code className="break-all">
                Original snapshot SHA-256 {origin.snapshotSha256}
              </code>
            </details>
          </div>
        )}
        {!done ? (
          <form
            ref={form}
            className="grid gap-3 min-w-0"
            onSubmit={(e) => {
              e.preventDefault();
              start();
            }}
          >
            <label>
              New branch
              <Input
                name="branch"
                required
                value={name}
                onChange={(e) => rename(e.target.value)}
                maxLength={32}
                pattern="[a-z][a-z0-9_\-]{0,31}"
                disabled={busy}
              />
            </label>
            <div className="flex flex-wrap justify-between gap-2 items-center">
              <span>Migration SQL</span>
              <div className="flex gap-1">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={busy}
                  onClick={() =>
                    document.getElementById("migration-file")?.click()
                  }
                >
                  <Upload />
                  Open .sql
                </Button>
                <input
                  type="file"
                  id="migration-file"
                  hidden
                  accept=".sql"
                  disabled={busy}
                  onChange={async (e) => {
                    const file = e.target.files?.[0];
                    e.target.value = "";
                    if (!file) return;
                    if (file.size > 256 * 1024)
                      return fail("Choose a UTF-8 SQL file up to 256 KiB.");
                    working(true);
                    try {
                      edit(
                        new TextDecoder("utf-8", { fatal: true }).decode(
                          await file.arrayBuffer(),
                        ),
                      );
                      fail("");
                    } catch {
                      fail("Could not read this UTF-8 file.");
                    } finally {
                      working(false);
                    }
                  }}
                />
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  aria-label="Save SQL file"
                  disabled={busy || !sql.trim()}
                  onClick={() => {
                    const a = document.createElement("a");
                    a.href = URL.createObjectURL(
                      new Blob([sql], { type: "text/plain;charset=utf-8" }),
                    );
                    a.download = "migration.sql";
                    a.click();
                    setTimeout(() => URL.revokeObjectURL(a.href), 5000);
                  }}
                >
                  <Download />
                </Button>
              </div>
            </div>
            <div
              inert={busy}
              className="min-w-0 overflow-hidden rounded-lg border"
            >
              <Editor
                label="Migration SQL"
                value={sql}
                onChange={edit}
                schema={catalog}
                onRun={() => form.current?.requestSubmit()}
              />
            </div>
            <small>
              Cmd/Ctrl+Enter tests the entire script in this tab. Inspect files
              before running them.
            </small>
            {error && (
              <p role="alert" className="break-words text-red-700">
                {error} Your workspace is unchanged.
              </p>
            )}
            <label className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={compareRows}
                disabled={busy}
                onChange={(event) => setCompareRows(event.target.checked)}
              />
              Compare rows in public tables
            </label>
            <Button type="submit" disabled={busy || !sql.trim()}>
              <Play />
              {busy ? "Testing…" : "Test on copy"}
            </Button>
          </form>
        ) : (
          <>
            <div className="flex flex-wrap items-center gap-2 rounded-lg border bg-emerald-50 p-3 text-emerald-950">
              <GitBranch size={16} />
              <b>{name}</b>
              <span className="ml-auto text-xs">
                {done.preview.results.length}{" "}
                {done.preview.results.length === 1 ? "statement" : "statements"}{" "}
                · {done.preview.ms} ms
              </span>
            </div>
            <div className="flex flex-wrap gap-1">
              {done.preview.results.map((r, i) => (
                <code key={i} className="rounded bg-muted py-1 px-2 text-xs">
                  {r.tag}
                </code>
              ))}
            </div>
            <SchemaReview
              origin={origin}
              diff={done.diff}
              impact={done.impact}
              base={base}
              branch={name}
              sql={sql}
              image={image}
              version={done.version}
            />
            <Results results={done.preview.results} />
            <div className="flex justify-end flex-wrap gap-2">
              <Button variant="outline" onClick={reset}>
                Edit SQL
              </Button>
              <Button
                onClick={() => {
                  if (!current.current) return;
                  const w = current.current;
                  current.current = null;
                  keep(w, done.preview, sql);
                }}
              >
                Keep branch
              </Button>
            </div>
          </>
        )}
        <Button variant="ghost" onClick={cancel}>
          Discard preview
        </Button>
      </DialogContent>
    </Dialog>
  );
}
