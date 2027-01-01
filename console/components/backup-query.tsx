// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import type { Entry } from "@/lib/query-archive";
import { startWorker } from "@/lib/browser-engine";

import { useEffect, useRef, useState } from "react";
import { GitBranch, Play } from "lucide-react";
import Editor from "./editor";
import ResultView, { type Result } from "./result-view";
import { Button } from "./ui/button";

export type BackupBranch = {
  name: string;
  schema: Record<string, string[]>;
  snapshots: number;
};

function sample(branch: BackupBranch) {
  const name = Object.keys(branch.schema)[0];
  return name
    ? 'SELECT * FROM public."' + name.replaceAll('"', '""') + '" LIMIT 10;'
    : "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public';";
}

export default function BackupQuery({
  image,
  importing,
  query,
  branches,
}: {
  importing?: boolean;
  query?: Entry;
  image: ArrayBuffer;
  branches: BackupBranch[];
}) {
  const [branch, select] = useState(branches[0]);
  const [sql, edit] = useState(() => sample(branches[0]));
  const [reply, show] = useState<{ sql: string; result: Result }>();
  const [error, fail] = useState("");
  const [busy, running] = useState(false);
  const cancel = useRef<(() => void) | null>(null);
  useEffect(() => () => cancel.current?.(), []);

  function run(query: string) {
    if (!query.trim() || cancel.current) return;
    show(undefined);
    fail("");
    const engine = new Worker("/runtime/engine.js", { type: "module" });
    running(true);
    const timer = setTimeout(
      () => finish("Local check exceeded 15 seconds."),
      15000,
    );
    function dispose() {
      clearTimeout(timer);
      engine.terminate();
      cancel.current = null;
    }
    function finish(message: string) {
      dispose();
      running(false);
      fail(message);
    }
    cancel.current = dispose;
    engine.onerror = () => finish("Could not run the local database engine.");
    let opened = false;
    engine.onmessage = ({ data }) => {
      if (data.error) return finish(data.error);
      if (!opened) {
        opened = true;
        engine.postMessage({ branch: branch.name, sql: query });
        return;
      }
      const result = data.results?.at(-1);
      if (data.active !== branch.name || !result)
        return finish(
          "No result for this branch. Run a query that returns rows.",
        );
      finish("");
      show({ sql: query, result });
    };
    // Structured cloning keeps the original bytes intact for restore.
    startWorker(engine, { image });
  }

  return (
    <details className="min-w-0 rounded-lg border p-3">
      <summary className="cursor-pointer font-medium">
        {importing ? "Test SQL locally" : "Query backup locally"}
      </summary>
      <p className="my-3 text-xs text-muted-foreground">
        Each run starts with a fresh copy. Changes are discarded. Only the last
        result is shown, up to 100 rows.
      </p>
      <label className="flex items-center gap-2 text-xs">
        <GitBranch size={14} /> {importing ? "Import branch" : "Backup branch"}
        <select
          className="min-w-0 flex-1 rounded border p-1"
          disabled={busy}
          value={branch.name}
          onChange={(e) => {
            const next = branches[e.target.selectedIndex];
            select(next);
            show(undefined);
            fail("");
            if (sql === sample(branch)) edit(sample(next));
          }}
        >
          {branches.map((b) => (
            <option key={b.name} value={b.name}>
              {b.name}
            </option>
          ))}
        </select>
      </label>
      {query && (
        <div className="my-3 grid min-w-0 gap-2 rounded-md bg-muted p-3">
          <small className="break-all">
            Selected from library · <b>{query.title}</b>
          </small>
          <Button
            variant="outline"
            size="sm"
            disabled={busy}
            onClick={() => {
              if (
                sql.trim() &&
                sql !== sample(branch) &&
                sql !== query.statement &&
                !confirm(
                  "Replace your local SQL draft with the selected query?",
                )
              )
                return;
              show(undefined);
              fail("");
              edit(query.statement);
            }}
          >
            Load selected query
          </Button>
        </div>
      )}
      <div className="my-3 overflow-hidden rounded-md border">
        <Editor
          label={importing ? "Import SQL" : "Backup SQL"}
          schema={branch.schema}
          value={sql}
          onChange={edit}
          onRun={run}
        />
      </div>
      <Button
        type="button"
        size="sm"
        disabled={busy || !sql.trim()}
        onClick={() => run(sql)}
      >
        <Play />
        {busy ? "Checking…" : "Run locally"}
      </Button>
      {error && (
        <p className="mt-2 break-all text-destructive" role="alert">
          {error}
        </p>
      )}
      {reply && (
        <div className="mt-3 min-w-0 overflow-hidden rounded-md border">
          <div className="bg-muted p-2 text-xs break-all">
            <strong>
              {branch.name} · {reply.result.tag}
            </strong>
            <code className="block max-h-20 overflow-auto whitespace-pre-wrap">
              {reply.sql}
            </code>
          </div>
          <div className="max-h-72 overflow-auto">
            <ResultView result={reply.result} />
          </div>
        </div>
      )}
    </details>
  );
}
