// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useRef, useState } from "react";
import { GitBranch } from "lucide-react";
import { startWorker } from "@/lib/browser-engine";
import { starters } from "@/lib/starters";

const sample = starters.find((s) => s.id === "subscriptions")!;
const sqlLink = (sql: string) =>
  "data:text/plain;charset=utf-8," + encodeURIComponent(sql + "\n");
type Run = { main: string; preview: string; image: ArrayBuffer };

export function Experiment({ initialPrice = 16 }: { initialPrice?: number }) {
  const [price, setPrice] = useState(initialPrice);
  const [run, setRun] = useState<Run>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const task = useRef<Worker | null>(null);
  const timer = useRef<number | undefined>(undefined);
  function stop() {
    window.clearTimeout(timer.current);
    task.current?.terminate();
    task.current = null;
  }
  useEffect(() => stop, []);
  const change =
    "UPDATE plans SET monthly_usd = " + price + " WHERE name = 'Team';";
  function compare() {
    stop();
    setRun(undefined);
    setBusy(true);
    setError("");
    function fail() {
      stop();
      setBusy(false);
      setError(
        "Could not run the browser engine. Retry or download the SQL below.",
      );
    }
    try {
      const worker = new Worker("/runtime/engine.js", { type: "module" });
      task.current = worker;
      timer.current = window.setTimeout(fail, 30000);
      let stage: "fork" | "verify" | "save" = "fork";
      let preview: string, main: string;
      worker.onerror = () => {
        if (task.current === worker) fail();
      };
      worker.onmessage = ({ data }) => {
        if (task.current !== worker) return;
        if (data.error) return fail();
        if (stage === "save") {
          if (!data.image?.byteLength) return fail();
          stop();
          setBusy(false);
          setRun({ main, preview, image: data.image });
          return;
        }
        const revenue = data.results
          ?.at(-1)
          ?.rows?.find((r: string[]) => r[0] === "Team")?.[2];
        if (revenue == null) return fail();
        if (stage === "fork") {
          if (data.active !== "preview") return fail();
          preview = revenue;
          stage = "verify";
          worker.postMessage({ branch: "main", sql: sample.query });
        } else {
          if (data.active !== "main") return fail();
          main = revenue;
          stage = "save";
          worker.postMessage({ save: true });
        }
      };
      startWorker(worker, {
        start: true,
        template: { seed: sample.seed },
        fork: "preview",
        sql: change + "\n" + sample.query,
      });
    } catch {
      fail();
    }
  }
  function download() {
    if (!run) return;
    const link = document.createElement("a");
    link.href = URL.createObjectURL(new Blob([run.image]));
    link.download = "seat-pricing.pga";
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 30000);
  }
  return (
    <section
      aria-label="Branch experiment"
      className="my-10 rounded-2xl bg-[#103e2c] p-5 text-white sm:p-9"
    >
      <div className="grid items-center gap-8 lg:grid-cols-2">
        <div>
          <h2 className="text-2xl font-semibold tracking-tight text-white!">
            Try a price change
          </h2>
          <p className="mt-3 leading-relaxed text-emerald-50">
            Two active teams have 15 seats at $12 each. Eight paused seats stay
            out of the total. Set a new price and run the revenue report on both
            branches.
          </p>
          <label
            className="mt-6 flex items-center justify-between font-semibold"
            htmlFor="seat-price"
          >
            Preview price per seat{" "}
            <span className="text-2xl tabular-nums">${price}</span>
          </label>
          <input
            className="my-4 block w-full accent-emerald-300"
            id="seat-price"
            type="range"
            min="5"
            max="30"
            step="1"
            disabled={busy}
            value={price}
            onChange={(e) => {
              setPrice(Number(e.target.value));
              setRun(undefined);
              setError("");
            }}
          />
          <button
            className="rounded-full bg-emerald-200 px-5 py-3 font-semibold text-emerald-950 disabled:opacity-60"
            onClick={compare}
            disabled={busy}
          >
            {busy ? "Running SQL…" : "Run both branches"}
          </button>
        </div>
        <div aria-live="polite">
          <p className="mb-3 text-sm text-emerald-100">
            Monthly Team revenue · PGArbor in this tab
          </p>
          {(["main", "preview"] as const).map((branch) => (
            <div
              className="mb-3 flex flex-wrap items-center justify-between gap-2 rounded-xl border border-white/25 p-4"
              key={branch}
            >
              <span className="flex items-center gap-2 font-mono">
                <GitBranch size={16} />
                {branch}
              </span>
              <output
                aria-label={branch + " revenue"}
                className="text-3xl font-semibold tabular-nums"
              >
                {run ? "$" + run[branch] : "—"}
              </output>
            </div>
          ))}
          {error && <p role="alert">{error}</p>}
          {run ? (
            <button className="underline underline-offset-4" onClick={download}>
              Download both branches (.pga)
            </button>
          ) : (
            <p className="text-sm">
              Each run starts from a new synthetic database.
            </p>
          )}
        </div>
      </div>
      <div className="mt-7 flex flex-wrap gap-5 border-t border-white/25 pt-5 text-sm font-semibold">
        <a
          download="baseline.sql"
          href={sqlLink(sample.seed + "\n" + sample.query)}
        >
          1. Download baseline SQL ↓
        </a>
        <a download="preview.sql" href={sqlLink(change + "\n" + sample.query)}>
          2. Download preview SQL ↓
        </a>
      </div>
    </section>
  );
}
