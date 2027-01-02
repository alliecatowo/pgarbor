// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import dynamic from "next/dynamic";
import Link from "next/link";
import { useEffect, useState, useRef } from "react";
import { Check, GitBranch, Play } from "lucide-react";
import type { Result } from "@/components/result-view";
import { grade, lessons, schema, seed } from "./lessons";
import { Snippet } from "../interactions";
const Editor = dynamic(() => import("@/components/editor"), {
  ssr: false,
  loading: () => <div className="h-[205px]">Loading editor…</div>,
});
type Report = Awaited<ReturnType<typeof grade>>;
function Rows({ label, result }: { label: string; result: Result }) {
  return (
    <div className="my-3 overflow-auto rounded-lg border">
      <table className="w-full text-left text-sm">
        <caption className="bg-emerald-50 px-3 py-2 text-left font-semibold">
          {label} · {result.total} rows
        </caption>
        <thead>
          <tr>
            {result.columns.map((c, i) => (
              <th key={i} className="px-3 py-2">
                {c.name}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {result.rows.slice(0, 8).map((row, i) => (
            <tr key={i} className="border-t">
              {row.map((v, j) => (
                <td className="px-3 py-1.5" key={j}>
                  {v ?? "NULL"}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
      {result.total > 8 && <small>Showing the first 8 rows</small>}
    </div>
  );
}
export function Course() {
  const [index, setIndex] = useState(0);
  const [drafts, setDrafts] = useState(() => lessons.map((l) => l.starter));
  const [done, setDone] = useState<number[]>([]);
  const [report, show] = useState<Report>();
  const [error, fail] = useState("");
  const [busy, setBusy] = useState(false);
  const task = useRef<AbortController | null>(null);
  const lesson = lessons[index];
  const sql = drafts[index];
  useEffect(() => () => task.current?.abort(), []);
  function clear() {
    task.current?.abort();
    task.current = null;
    show(undefined);
    fail("");
    setBusy(false);
  }
  function edit(value: string) {
    clear();
    setDrafts((old) => old.map((s, i) => (i === index ? value : s)));
  }
  function choose(i: number) {
    clear();
    setIndex(i);
    requestAnimationFrame(() =>
      document.getElementById("lesson-title")?.focus(),
    );
  }
  async function run() {
    clear();
    if (!sql.trim() || sql.length > 32000)
      return fail("Enter a query up to 32,000 characters.");
    const controller = new AbortController();
    task.current = controller;
    setBusy(true);
    const timer = setTimeout(() => controller.abort(), 30000);
    try {
      const result = await grade(index, sql, controller.signal);
      if (task.current !== controller) return;
      show(result);
      if (result.passed)
        setDone((prev) => (prev.includes(index) ? prev : [...prev, index]));
    } catch (e) {
      if (task.current === controller)
        fail(
          controller.signal.aborted
            ? "Time limit reached. Try a smaller query."
            : e instanceof Error
              ? e.message
              : "Unable to run SQL.",
        );
    } finally {
      clearTimeout(timer);
      if (task.current === controller) {
        task.current = null;
        setBusy(false);
      }
    }
  }
  return (
    <section aria-label="SQL lessons">
      <div
        className="directory-controls"
        role="group"
        aria-label="Choose lesson"
      >
        {lessons.map((l, i) => (
          <button
            key={l.title}
            aria-pressed={index === i}
            onClick={() => choose(i)}
          >
            {done.includes(i) && (
              <Check aria-label="Completed" className="mr-1 inline" size={15} />
            )}
            {i + 1}. {l.title}
          </button>
        ))}
      </div>
      <div className="chapter-copy !mt-5 !pt-7" key={index}>
        <div className="min-w-0">
          <p className="kicker">{done.length} of 4 complete</p>
          <h2 id="lesson-title" tabIndex={-1} className="scroll-mt-24">
            {lesson.goal}
          </h2>
          <p>{lesson.task}</p>
          <details>
            <summary>Tables and sample rows</summary>
            <Snippet text={seed} language="sql" />
          </details>
          <details>
            <summary>Hint</summary>
            <p>{lesson.hint}</p>
          </details>
          <details>
            <summary>Show solution</summary>
            <Snippet text={lesson.answer} language="sql" />
          </details>
          <Link href="/docs/branching/">How branches work →</Link>
        </div>
        <div className="min-w-0">
          <div className="overflow-hidden rounded-xl border border-emerald-900/20 bg-white text-slate-900">
            <div className="flex items-center gap-2 bg-[#103e2c] px-4 py-3 font-mono text-sm text-white">
              <GitBranch size={16} /> main → practice
            </div>
            <Editor
              label="Lesson SQL"
              schema={schema}
              onChange={edit}
              value={sql}
              onRun={() => void run()}
            />
            <div className="flex flex-wrap items-center gap-4 border-t p-3 text-sm font-semibold">
              <button
                className="flex items-center gap-2 rounded-lg bg-[#103e2c] px-4 py-2 text-white"
                onClick={() => (busy ? clear() : void run())}
              >
                {!busy && <Play size={14} />}
                {busy ? "Cancel" : "Check answer"}
              </button>
              <button onClick={() => edit(lesson.starter)}>Reset SQL</button>
            </div>
          </div>
          <div className="my-3 text-sm">
            Ctrl / ⌘ + Enter checks the full editor. Progress lasts until you
            leave this page.
          </div>
          {error && (
            <div
              className="break-words rounded-lg bg-red-50 p-3 text-red-900"
              role="alert"
            >
              {error}
            </div>
          )}
          <div role="status" className="font-semibold">
            {busy
              ? "Running on a fresh branch…"
              : report?.passed
                ? "Passed both datasets. Main is unchanged."
                : report?.alternate
                  ? "Sample passed. Compare your result with the target on the second dataset."
                  : report
                    ? "Compare your rows with the target below."
                    : ""}
          </div>
          {report && (
            <>
              {report.alternate && (
                <Rows label="Second dataset" result={report.main} />
              )}
              <Rows label="Practice" result={report.actual} />
              {!report.match && (
                <Rows label="Target" result={report.expected} />
              )}
              {lesson.write && !report.alternate && (
                <Rows label="Main" result={report.main} />
              )}
              {report.passed &&
                (index < lessons.length - 1 ? (
                  <button
                    className="font-semibold underline"
                    onClick={() => choose(index + 1)}
                  >
                    Next lesson →
                  </button>
                ) : (
                  <Link href="/migration-check/">Try a migration →</Link>
                ))}
            </>
          )}
        </div>
      </div>
    </section>
  );
}
