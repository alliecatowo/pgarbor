// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import dynamic from "next/dynamic";
import { useEffect, useRef, useState } from "react";
import { Download, Play, Upload } from "lucide-react";
import { startWorker } from "@/lib/browser-engine";
import SchemaReview, {
  changes,
  type Inspection,
} from "@/components/schema-review";
import { Button } from "@/components/ui/button";
const Editor = dynamic(() => import("@/components/editor"), {
  ssr: false,
  loading: () => <div className="h-[205px]">Loading editor…</div>,
});
const empty = {};
const example = [
  `CREATE TABLE tickets (
  id integer PRIMARY KEY,
  price integer NOT NULL
);
INSERT INTO tickets VALUES
  (1, 35), (2, 45), (3, 0);`,
  `-- Remove complimentary tickets
DELETE FROM tickets WHERE price = 0;
ALTER TABLE tickets ADD CONSTRAINT
  paid_ticket CHECK (price > 0);
CREATE INDEX by_price ON tickets (price);`,
];
const limit = 256 * 1024;
type Report = {
  source: ArrayBuffer;
  file: ArrayBuffer;
  before: Inspection;
  after: Inspection;
  sql: string;
};
export function Lab() {
  const [scripts, setScripts] = useState(example);
  const [report, setReport] = useState<Report>();
  const [error, setError] = useState("");
  const [status, setStatus] = useState("");
  const task = useRef<{ worker: Worker; timer: number } | null>(null);
  const generation = useRef(0);
  function stop() {
    generation.current++;
    if (task.current) {
      task.current.worker.terminate();
      clearTimeout(task.current.timer);
      task.current = null;
    }
  }
  useEffect(() => stop, []);
  function reset() {
    stop();
    setStatus("");
    setError("");
    setReport(undefined);
  }
  function edit(i: number, value: string) {
    reset();
    setScripts((prev) => prev.map((s, index) => (i === index ? value : s)));
  }
  async function load(i: number, file: File) {
    reset();
    if (file.size > limit) return setError("Choose a SQL file up to 256 KiB.");
    const token = generation.current;
    setStatus("Reading file");
    try {
      const sql = new TextDecoder("utf-8", { fatal: true }).decode(
        await file.arrayBuffer(),
      );
      if (token !== generation.current) return;
      if (sql.includes("\u0000")) throw Error();
      edit(i, sql.replace(/\r\n?/g, "\n"));
    } catch {
      if (token === generation.current) {
        reset();
        setError("Choose a plain UTF-8 SQL file without NUL characters.");
      }
    }
  }
  function run() {
    if (status || task.current) return;
    reset();
    const [baseline, sql] = scripts;
    if (!sql.trim()) return setError("Enter a migration in the second editor.");
    if (scripts.some((s) => s.includes("\u0000") || new Blob([s]).size > limit))
      return setError(
        "Use up to 256 KiB of SQL per editor without NUL characters.",
      );
    let stage = "Starting engine";
    function fail(reason: string) {
      stop();
      setStatus("");
      setError(stage + " · " + reason);
    }
    try {
      const worker = new Worker("/runtime/engine.js", { type: "module" });
      task.current = {
        worker,
        timer: window.setTimeout(
          () => fail("Exceeded 30 seconds. Try a smaller script."),
          30000,
        ),
      };
      function send(next: string, job: object) {
        stage = next;
        setStatus(stage);
        worker.postMessage(job);
      }
      let before: Inspection;
      let source: ArrayBuffer;
      worker.onerror = () => {
        if (task.current?.worker === worker)
          fail("Worker stopped. Try a smaller script or reload.");
      };
      worker.onmessage = ({ data: d }) => {
        if (task.current?.worker !== worker) return;
        if (d.error) return fail(d.error);
        if (!d.image && d.txn !== "I")
          return fail("End the transaction with COMMIT or ROLLBACK.");
        switch (stage) {
          case "Starting engine":
            return send("Baseline", {
              sql: baseline,
              inspect: true,
              rowPhase: "before",
            });
          case "Baseline":
            if (!d.inspection || d.active !== "main")
              return fail("Could not inspect main.");
            before = d.inspection;
            return send("Saving baseline", { save: true });
          case "Saving baseline":
            if (!d.image) return fail("No database file returned.");
            source = d.image;
            return send("Creating branch", { fork: "migration" });
          case "Creating branch":
            if (d.active !== "migration")
              return fail("Could not isolate the migration.");
            return send("Migration", { sql, inspect: true, rowPhase: "after" });
          case "Migration":
            if (!d.inspection?.impact || d.active !== "migration")
              return fail("Could not inspect the migration.");
            const after = d.inspection;
            send("Preparing download", { save: true });
            worker.onmessage = ({ data }) => {
              if (task.current?.worker !== worker) return;
              if (!data.image)
                return fail(data.error || "Could not export branches.");
              stop();
              setStatus("");
              setReport({ source, file: data.image, before, after, sql });
            };
        }
      };
      setStatus(stage);
      startWorker(worker, { start: true, blank: true });
    } catch {
      fail("Browser engine unavailable. Reload and try again.");
    }
  }
  function download() {
    if (!report) return;
    const a = document.createElement("a");
    a.href = URL.createObjectURL(new Blob([report.file]));
    a.download = "migration.pga";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 5000);
  }
  return (
    <div className="mt-9 space-y-5">
      <div className="grid gap-5 lg:grid-cols-2">
        {["Baseline", "Migration"].map((name, i) => (
          <div key={name} className="min-w-0 rounded-xl border overflow-hidden">
            <div className="flex items-center flex-wrap justify-between gap-2 bg-emerald-50 p-3">
              <strong>
                {i + 1} · {name}
              </strong>
              <label className="relative inline-flex gap-2 items-center text-sm rounded p-1 has-focus-visible:ring-2">
                <Upload size={15} />
                Load SQL
                <input
                  type="file"
                  aria-label={"Load " + name + " SQL"}
                  accept=".sql,.txt"
                  className="absolute inset-0 w-full opacity-0 cursor-pointer"
                  onChange={(e) => {
                    const file = e.target.files?.[0];
                    e.target.value = "";
                    if (file) void load(i, file);
                  }}
                />
              </label>
            </div>
            <Editor
              schema={empty}
              label={name + " SQL"}
              value={scripts[i]}
              onChange={(value) => edit(i, value)}
              onRun={run}
            />
          </div>
        ))}
      </div>
      <div className="flex flex-wrap items-center gap-3">
        {status ? (
          <Button onClick={reset}>Cancel</Button>
        ) : (
          <Button onClick={run}>
            <Play />
            Check migration
          </Button>
        )}
        <Button
          variant="outline"
          onClick={() => {
            reset();
            setScripts(["", ""]);
          }}
        >
          Clear both
        </Button>
        <Button
          variant="ghost"
          onClick={() => {
            reset();
            setScripts(example);
          }}
        >
          Load example
        </Button>
        <span role="status" className="text-sm text-emerald-900">
          {status ||
            (report
              ? "Both scripts finished"
              : "Runs both full scripts · 256 KiB each · 30 seconds")}
        </span>
      </div>
      {error && (
        <div
          role="alert"
          className="rounded-xl p-4 bg-red-50 text-red-900 break-all"
        >
          {error}
        </div>
      )}
      {report && (
        <div className="rounded-xl border p-4 space-y-4 wrap-anywhere">
          <div className="flex flex-wrap gap-3 items-center justify-between">
            <strong>main → migration</strong>
            <Button variant="outline" onClick={download}>
              <Download />
              Save database
            </Button>
          </div>
          <p className="text-sm">
            The database contains both branches and their history. Reports
            include schema definitions and may reveal literal values. Check
            files before sharing.
          </p>
          <SchemaReview
            base="main"
            branch="migration"
            diff={changes(report.before, report.after)}
            impact={report.after.impact}
            version={report.before.version}
            image={report.source}
            sql={report.sql}
          />
        </div>
      )}
    </div>
  );
}
