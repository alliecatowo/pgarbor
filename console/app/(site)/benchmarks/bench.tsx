// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useRef, useState, useEffect } from "react";
import { Activity } from "lucide-react";
type Result = {
  name: string;
  sql: string;
  rows: number;
  medianMs: number;
  p95Ms: number;
  expected: number;
};
type Report = { wasmSha256: string; results: Result[] };
type Session = { worker: Worker; timer: number };
function stop(session: Session) {
  window.clearTimeout(session.timer);
  session.worker.terminate();
}
const action =
  "cursor-pointer rounded-full bg-emerald-200 px-4 py-2 font-semibold text-emerald-950";
export function Bench() {
  const current = useRef<Session | null>(null);
  const [progress, status] = useState("");
  const [error, warn] = useState(false);
  const [report, show] = useState<Report>();
  useEffect(
    () => () => {
      if (current.current) stop(current.current);
      current.current = null;
    },
    [],
  );
  function finish(session: Session, failed = false, result?: Report) {
    if (current.current !== session) return;
    stop(session);
    current.current = null;
    status("");
    warn(failed);
    show(result);
  }
  function run() {
    if (current.current) return;
    warn(false);
    show(undefined);
    try {
      const worker = new Worker("/runtime/benchmark.js", { type: "module" });
      const session: Session = {
        worker,
        timer: window.setTimeout(() => finish(session, true), 60000),
      };
      current.current = session;
      status("Loading engine…");
      worker.onerror = worker.onmessageerror = () => finish(session, true);
      worker.onmessage = ({ data }) => {
        if (current.current !== session) return;
        if (data.progress) status(data.progress);
        else finish(session, !data.report, data.report);
      };
      worker.postMessage("start");
    } catch {
      if (current.current) finish(current.current, true);
      else warn(true);
    }
  }
  const max = Math.max(...(report?.results.map((r) => r.p95Ms) ?? []), 0.001);
  return (
    <section className="price-model mt-10" aria-label="Browser benchmark">
      <div className="model-title">
        <Activity aria-hidden />
        Query latency<span>Milliseconds per call</span>
      </div>
      <div className="flex flex-wrap items-center gap-4">
        {progress ? (
          <button
            className={action}
            onClick={() => current.current && finish(current.current)}
          >
            Cancel
          </button>
        ) : (
          <button className={action} onClick={run}>
            {report ? "Run again" : "Run benchmark"}
          </button>
        )}
        <span role="status">
          {progress || (report ? "All results verified" : "")}
        </span>
        {report && (
          <a
            download="pgarbor-browser.json"
            href={
              "data:application/json;charset=utf-8," +
              encodeURIComponent(JSON.stringify(report, null, 2))
            }
          >
            Download JSON ↓
          </a>
        )}
      </div>
      {error && (
        <p role="alert">
          Couldn’t finish a verified run. Check your connection and try again
          with WebAssembly enabled.
        </p>
      )}
      {!report && (
        <p>
          Keep this tab active. The first run loads the engine. Each test uses
          generated orders and leaves your databases untouched.
        </p>
      )}
      {report && (
        <>
          <p>
            WASM {report.wasmSha256.slice(0, 12)} · The bright bar shows the
            median. The lighter extension reaches P95. All six bars share one
            scale.
          </p>
          <div className="grid gap-6">
            {report.results.slice(0, 3).map((first) => (
              <div key={first.sql}>
                <strong>{first.name}</strong>
                <code className="mb-3 block text-sm text-emerald-200">
                  {first.sql}
                </code>
                {report.results
                  .filter((r) => r.sql === first.sql)
                  .map((row) => (
                    <div className="mb-3" key={row.rows}>
                      <div className="flex flex-wrap justify-between gap-1 text-sm tabular-nums">
                        <span>{row.rows} rows</span>
                        <span>
                          Median {row.medianMs.toFixed(3)} ms · P95{" "}
                          {row.p95Ms.toFixed(3)} ms
                        </span>
                      </div>
                      <div aria-hidden className="mt-1 h-2 rounded bg-white/10">
                        <div
                          className="h-full rounded bg-emerald-100/40"
                          style={{ width: (row.p95Ms / max) * 100 + "%" }}
                        >
                          <div
                            className="h-full rounded bg-emerald-200"
                            style={{
                              width:
                                (row.p95Ms
                                  ? (row.medianMs / row.p95Ms) * 100
                                  : 0) + "%",
                            }}
                          />
                        </div>
                      </div>
                    </div>
                  ))}
              </div>
            ))}
          </div>
        </>
      )}
    </section>
  );
}
