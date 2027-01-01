// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import Link from "next/link";

const cap = 120;
const maxFile = 1024 * 1024;
const bytes = (n: number) =>
  n.toLocaleString("en-US") + (n === 1 ? " byte" : " bytes");

export function Planner() {
  const [counts, change] = useState([4, 40, 24]);
  const total = counts.reduce((sum, n) => sum + n, 0);
  return (
    <section
      className="price-model choice-panel"
      aria-label="Daily request planner"
    >
      <h2 className="model-title">
        Plan a day <span>Example workload</span>
      </h2>
      {["Cloud SQL opens", "Console batches", "App and CI batches"].map(
        (name, i) => (
          <div className="mb-3" key={name}>
            <label htmlFor={"load-" + i}>
              {name}
              <b className="tabular-nums">{counts[i]}</b>
            </label>
            <input
              className="w-full accent-[#bdfcd1]"
              id={"load-" + i}
              type="range"
              min="0"
              max={cap}
              value={counts[i]}
              onChange={(event) => {
                const next = event.currentTarget.valueAsNumber;
                change((values) => values.map((v, j) => (j === i ? next : v)));
              }}
            />
          </div>
        ),
      )}
      <div className="model-row">
        <strong>
          {total} / {cap}
        </strong>
        <span>Cloud requests</span>
      </div>
      <div className="h-2 rounded-full overflow-hidden bg-white/15 mb-4">
        <div
          className={
            total > cap ? "h-full bg-amber-300" : "h-full bg-emerald-300"
          }
          style={{ width: Math.min(100, (100 * total) / cap) + "%" }}
        />
      </div>
      <p aria-live="polite">
        {total > cap
          ? `${total - cap} over the daily limit. Move some runs to the browser or spread them across UTC days.`
          : total === cap
            ? "At the daily limit. Leave room for retries."
            : `${cap - total} requests left for retries and other operations.`}
      </p>
    </section>
  );
}

export function FileSize() {
  const [size, setSize] = useState<number>();
  return (
    <div className="min-w-0">
      <p>
        Choose a local .pga to compare its size with the 1 MiB upload limit.
        This check uses only the byte count. It never reads or uploads the
        contents and cannot verify the file format.
      </p>
      <label className="block rounded-xl border p-4">
        <strong>Check a .pga file</strong>
        <input
          type="file"
          accept=".pga"
          className="block w-full mt-3 text-sm file:mr-3 file:cursor-pointer file:rounded-full file:bg-[#123e2c] file:text-white file:px-4 file:py-2"
          onChange={(event) => setSize(event.currentTarget.files?.[0]?.size)}
        />
      </label>
      <div aria-live="polite" className="mt-4">
        {size !== undefined &&
          (size === 0 ? (
            "Empty file. Choose a nonempty database."
          ) : size > maxFile ? (
            <>
              <p>
                {bytes(size - maxFile)} over the limit. Keep working locally or
                export a smaller test dataset.
              </p>
              <Link href="/install/">Run locally →</Link>
            </>
          ) : (
            <>
              <p>
                {size === maxFile
                  ? "Exactly at the limit. A larger save will fail."
                  : bytes(maxFile - size) +
                    " below the limit. Future branches and snapshots share that space."}
              </p>
              <Link href="/console">
                Open Projects to import a trusted file →
              </Link>
            </>
          ))}
      </div>
    </div>
  );
}
