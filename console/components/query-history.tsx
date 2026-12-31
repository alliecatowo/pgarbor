// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { ChevronRight, Download, History } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

export type Entry = {
  branch: string;
  time: number;
  kind: "SQL" | "Draft" | "Database";
  text: string;
  error?: string;
  ms?: string;
};
function download(entry: Entry) {
  const a = document.createElement("a");
  a.href = URL.createObjectURL(
    new Blob([entry.text], { type: "application/sql" }),
  );
  a.download = "pgarbor-" + entry.time + ".sql";
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 5000);
}

export function QueryHistory({
  entries,
  active,
  disabled,
  load,
  clear,
}: {
  entries: Entry[];
  active: string;
  disabled: boolean;
  load: (sql: string) => void;
  clear: () => void;
}) {
  const [query, search] = useState("");
  const [branch, filterBranch] = useState("");
  const [kind, filterKind] = useState("");
  const term = query.trim().toLowerCase();
  const visible = entries.filter(
    (e) =>
      (!branch || branch === e.branch) &&
      (!kind || (kind === "Failed" ? e.error : kind === e.kind)) &&
      (!term ||
        e.text.toLowerCase().includes(term) ||
        e.error?.toLowerCase().includes(term)),
  );
  function reset() {
    search("");
    filterKind("");
    filterBranch("");
  }
  return (
    <section aria-label="Query history" className="panel min-w-0 bg-white">
      <div className="grid gap-3 border-b p-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h2 className="flex items-center gap-2 font-semibold">
            <History className="size-4" />
            This tab · {entries.length} of 50
          </h2>
          <Button
            size="sm"
            variant="outline"
            disabled={disabled || !entries.length}
            onClick={() => {
              if (
                confirm(
                  "Clear this tab’s activity and retained drafts? Your current editor text and database will stay.",
                )
              ) {
                clear();
                reset();
              }
            }}
          >
            Clear history
          </Button>
        </div>
        <p className="text-sm break-words">
          Open SQL on <strong className="break-all">{active}</strong> without
          running it. Your current draft moves here. The oldest entry drops off
          at 50.
        </p>
        <div className="flex flex-wrap gap-2">
          <Input
            type="search"
            aria-label="Search activity"
            placeholder="Search SQL, errors and actions"
            value={query}
            onChange={(e) => search(e.target.value)}
            className="min-w-0 flex-1 basis-56"
          />
          <select
            className="max-w-full min-w-0 rounded-lg border p-2 text-sm"
            aria-label="Activity branch"
            value={branch}
            onChange={(e) => filterBranch(e.target.value)}
          >
            <option value="">All branches</option>
            {[...new Set(entries.map((e) => e.branch))].map((name) => (
              <option key={name} value={name}>
                {name}
              </option>
            ))}
          </select>
          <select
            className="max-w-full rounded-lg border p-2 text-sm"
            aria-label="Activity type"
            value={kind}
            onChange={(e) => filterKind(e.target.value)}
          >
            <option value="">All activity</option>
            {["SQL", "Failed", "Draft", "Database"].map((k) => (
              <option key={k}>{k}</option>
            ))}
          </select>
        </div>
      </div>
      {!visible.length && (
        <p role="status" className="p-4 text-sm">
          {entries.length ? (
            <>
              No matches.{" "}
              <button className="underline" onClick={reset}>
                Clear filters
              </button>
            </>
          ) : (
            "Run SQL to start a new history."
          )}
        </p>
      )}
      {visible.map((entry, index) => (
        <details
          className="group border-b last:border-0"
          key={entry.time + ":" + index}
        >
          <summary className="flex cursor-pointer list-none items-center gap-3 p-4 hover:bg-emerald-50">
            <ChevronRight
              aria-hidden="true"
              className="size-4 shrink-0 group-open:rotate-90"
            />
            <span className="min-w-0 flex-1">
              <span className="flex flex-wrap gap-x-3 text-xs text-muted-foreground">
                <strong className="break-all text-emerald-800">
                  {entry.branch}
                </strong>
                <span>{entry.kind}</span>
                <time dateTime={new Date(entry.time).toISOString()}>
                  {new Date(entry.time).toLocaleTimeString()}
                </time>
                {entry.error ? (
                  <span className="text-red-700">Failed</span>
                ) : (
                  entry.ms && <span>{entry.ms} ms</span>
                )}
              </span>
              <code
                className={
                  entry.kind === "Database"
                    ? "mt-1 block truncate text-sm group-open:whitespace-normal group-open:break-all"
                    : "mt-1 block truncate text-sm group-open:hidden"
                }
              >
                {entry.text}
              </code>
            </span>
          </summary>
          <div className="grid min-w-0 gap-3 px-4 pb-4">
            {entry.kind === "Database" ? (
              <p className="text-xs text-muted-foreground">
                {new Date(entry.time).toLocaleString()}
              </p>
            ) : (
              <pre className="max-h-72 overflow-auto rounded-lg bg-slate-50 p-3 font-mono text-xs whitespace-pre-wrap break-all">
                {entry.text}
              </pre>
            )}
            {entry.error && (
              <p className="break-all text-sm text-red-800">{entry.error}</p>
            )}
            {entry.kind !== "Database" && (
              <>
                {active !== entry.branch && (
                  <p className="text-xs break-all">
                    This text came from {entry.branch}. Your editor will stay on{" "}
                    {active}.
                  </p>
                )}
                <div className="flex flex-wrap gap-2">
                  <Button
                    size="sm"
                    disabled={disabled}
                    onClick={() => load(entry.text)}
                  >
                    Open SQL
                  </Button>
                  <Button
                    size="sm"
                    variant="outline"
                    onClick={() => download(entry)}
                  >
                    <Download />
                    Download SQL
                  </Button>
                </div>
              </>
            )}
          </div>
        </details>
      ))}
    </section>
  );
}
