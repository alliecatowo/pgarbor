// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { ArrowLeft, Cloud, GitBranch, Play, Save } from "lucide-react";
import dynamic from "next/dynamic";
import { Button } from "./ui/button";
import ResultView, { type Result } from "./result-view";
const Editor = dynamic(() => import("./editor"), { ssr: false });
type State = { revision: number; remaining: number; branches: string[] };
export async function execute(
  owner: string,
  revision: number,
  branch = "main",
  sql = "",
  save = false,
) {
  const response = await fetch("/api/free/workspace/query", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      "x-workspace-owner": owner,
      "x-revision": String(revision),
    },
    body: JSON.stringify({ branch, sql, save }),
  });
  if (response.status === 409)
    throw Error(
      "This project changed. Copy your SQL and reopen Cloud SQL from Projects.",
    );
  if (response.status === 429)
    throw Error(
      "Request limit reached. Wait a minute or use the browser editor. Daily queries reset at midnight UTC.",
    );
  if (response.status === 400 || response.status === 413)
    throw Error("Check your SQL length. The limit is 8,192 characters.");
  if (!response.ok && response.status !== 422)
    throw Error(
      "Could not confirm execution. Check your project before retrying.",
    );
  return (await response.json()) as State & {
    error?: string;
    results?: Result[];
  };
}
export default function CloudSql({
  owner,
  name,
  initial,
}: {
  owner: string;
  name: string;
  initial: State;
}) {
  const [state, setState] = useState(initial);
  const [branch, pick] = useState("main");
  const [text, edit] = useState(
    "SELECT table_name FROM information_schema.tables\nWHERE table_schema = 'public' ORDER BY table_name;",
  );
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");
  const [results, show] = useState<Result[]>([]);
  const [index, select] = useState(0);
  const [status, report] = useState("");
  const result = results[index];
  async function run(sql: string, save = false) {
    if (busy || !sql.trim()) return;
    if (
      save &&
      !confirm(
        "Run the full editor and save changes to " +
          branch +
          "? This may expire the oldest previous save.",
      )
    )
      return;
    lock(true);
    fail("");
    report("");
    show([]);
    const start = performance.now();
    try {
      const data = await execute(owner, state.revision, branch, sql, save);
      setState({
        ...state,
        remaining: data.remaining,
        revision: data.revision ?? state.revision,
      });
      if (data.error) throw Error(data.error);
      const rows = data.results ?? [];
      show(rows);
      select(Math.max(0, rows.length - 1));
      report(
        (save ? "Saved to " + branch : "Changes discarded") +
          " · " +
          Math.round(performance.now() - start) +
          " ms",
      );
    } catch (e) {
      fail(
        e instanceof Error && !(e instanceof TypeError)
          ? e.message
          : "Connection lost. Check your project before retrying.",
      );
    } finally {
      lock(false);
    }
  }
  return (
    <main className="min-h-dvh bg-slate-50 p-3 sm:p-8">
      <section className="mx-auto max-w-5xl grid gap-4">
        <header className="flex flex-wrap items-center gap-3">
          <Button
            variant="outline"
            disabled={busy}
            onClick={() => location.reload()}
          >
            <ArrowLeft />
            Projects
          </Button>
          <strong className="break-all">{name}</strong>
          <label className="flex min-w-0 items-center gap-2">
            <GitBranch size={16} />
            <select
              aria-label="Cloud branch"
              disabled={busy}
              value={branch}
              onChange={(e) => {
                pick(e.target.value);
                show([]);
                report("");
                fail("");
              }}
            >
              {state.branches.map((b) => (
                <option key={b}>{b}</option>
              ))}
            </select>
          </label>
          <small className="sm:ml-auto">
            {state.remaining} requests left today · UTC
          </small>
        </header>
        <div className="min-w-0 overflow-hidden rounded-xl border bg-white shadow-sm">
          <div className="p-4 border-b">
            <h1 className="flex gap-2 items-center text-lg font-semibold">
              <Cloud />
              Cloud SQL
            </h1>
            <p className="text-sm text-muted-foreground">
              Each run starts from the saved branch. Run discards writes. Run
              &amp; save applies the full editor in one update.
            </p>
          </div>
          <Editor
            value={text}
            onRun={(sql) => void run(sql)}
            onChange={edit}
            schema={{}}
          />
          <div className="flex flex-wrap gap-2 items-center border-t p-3">
            <span className="mr-auto text-sm" role="status">
              {busy ? "Running on PGArbor…" : status}
            </span>
            <Button
              variant="outline"
              disabled={busy || !text.trim()}
              onClick={() => void run(text)}
            >
              <Play />
              Run
            </Button>
            <Button
              disabled={busy || !text.trim()}
              onClick={() => void run(text, true)}
            >
              <Save />
              Run &amp; save
            </Button>
          </div>
        </div>
        <div className="min-w-0 rounded-xl border bg-white overflow-auto p-4 shadow-sm">
          {error ? (
            <p role="alert" className="break-words text-red-700">
              {error}
            </p>
          ) : result ? (
            <>
              <div className="flex flex-wrap gap-2 items-center pb-3">
                {results.map((entry, i) => (
                  <Button
                    key={i}
                    size="sm"
                    variant={i === index ? "secondary" : "ghost"}
                    onClick={() => select(i)}
                  >
                    {i + 1} · {entry.tag}
                  </Button>
                ))}
                <small>
                  {result.rows.length} of {result.total} rows
                </small>
              </div>
              {result.columns.length > 0 && (
                <ResultView key={index} result={result} />
              )}
            </>
          ) : (
            <p className="text-sm text-muted-foreground">
              Results appear here. Use ⌘ or Ctrl + Enter to run selected SQL
              without saving.
            </p>
          )}
        </div>
      </section>
    </main>
  );
}
