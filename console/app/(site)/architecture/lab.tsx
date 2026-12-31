// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useRef, useState } from "react";
import { GitBranch, Download } from "lucide-react";
import { experiment } from "./experiment";

export function BranchLab() {
  const [count, setCount] = useState(20);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(false);
  const [result, show] = useState<Awaited<ReturnType<typeof experiment>>>();
  const current = useRef<AbortController | null>(null);
  useEffect(() => () => current.current?.abort(), []);
  async function run() {
    if (current.current) return;
    const controller = new AbortController();
    current.current = controller;
    setBusy(true);
    setError(false);
    show(undefined);
    try {
      const data = await experiment(
        count,
        AbortSignal.any([controller.signal, AbortSignal.timeout(45000)]),
      );
      if (!controller.signal.aborted) show(data);
    } catch {
      if (!controller.signal.aborted) setError(true);
    } finally {
      current.current = null;
      setBusy(false);
    }
  }
  function download() {
    if (!result) return;
    const link = document.createElement("a");
    const url = URL.createObjectURL(new Blob([result.image]));
    link.href = url;
    link.download = "restock.pga";
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 30000);
  }
  return (
    <section className="price-model" aria-label="Branch experiment">
      <div className="model-title">
        <GitBranch aria-hidden size={22} />
        Branch experiment<span>In this tab</span>
      </div>
      <label>
        Products to restock<output>{count} / 100</output>
        <input
          type="range"
          min={1}
          max={100}
          value={count}
          disabled={busy}
          aria-label="Products to restock"
          onChange={(e) => {
            setCount(e.target.valueAsNumber);
            show(undefined);
            setError(false);
          }}
        />
      </label>
      <p>
        Start with 10 units of each product. Fork <code>main</code>, then add
        one unit to each selected product on <code>restock</code>.
      </p>
      <button
        type="button"
        disabled={busy}
        onClick={run}
        className="cursor-pointer rounded-full bg-emerald-200 px-4 py-2 font-semibold text-emerald-950 disabled:opacity-70"
      >
        {busy ? "Running locally…" : result ? "Run again" : "Run experiment"}
      </button>
      <div aria-live="polite" aria-atomic="true">
        {error && (
          <p>
            Couldn’t verify the exported branches. Check your connection and try
            again in a browser with WebAssembly.
          </p>
        )}
        {result && (
          <div className="mt-6">
            {(
              [
                ["Original", result.original],
                ["After fork", result.branched],
                ["After update", result.image.byteLength],
              ] as const
            ).map(([label, size]) => (
              <div className="mb-4" key={label}>
                <div className="mb-1 flex flex-wrap justify-between gap-1 text-sm">
                  <span>{label}</span>
                  <span className="font-mono">
                    {size.toLocaleString("en-US")} bytes
                  </span>
                </div>
                <div className="h-2 overflow-hidden rounded-full bg-white/15">
                  <div
                    className="h-full rounded-full bg-emerald-300"
                    style={{
                      width:
                        (100 * size) /
                          Math.max(
                            result.original,
                            result.branched,
                            result.image.byteLength,
                          ) +
                        "%",
                    }}
                  />
                </div>
              </div>
            ))}
            <p>Verified after reopening the file</p>
            <div className="model-row">
              <span>main</span>
              <strong>{result.main} units</strong>
            </div>
            <div className="model-row">
              <span>restock</span>
              <strong>{result.restock} units</strong>
            </div>
          </div>
        )}
      </div>
      {result && (
        <button
          type="button"
          className="mt-4 inline-flex cursor-pointer items-center gap-2 text-emerald-200 underline"
          onClick={download}
        >
          <Download size={16} />
          Download restock.pga
        </button>
      )}
    </section>
  );
}
