// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useRef, useState } from "react";
import Link from "next/link";
import { Snippet } from "../interactions";
import { inspectSample, sampleText } from "./sample";
const example = inspectSample(sampleText, 1900000000);
const command = `(set -Ce; umask 077
  test -s "$PGARBOR_METRICS_FILE"
  { printf 'Authorization: Bearer '
    cat "$PGARBOR_METRICS_FILE"
    printf '\\n'
  } | curl -fsS -H @- https://pgarbor.vercel.app/api/free/metrics > sample.prom
)`;
export function Inspector() {
  const [report, setReport] = useState<typeof example | undefined>(example);
  const [error, fail] = useState(false);
  const pending = useRef(0);
  async function open(file: File) {
    const id = ++pending.current;
    setReport(undefined);
    fail(false);
    try {
      if (file.size > 65536) throw Error();
      const result = inspectSample(await file.text());
      if (id === pending.current) setReport(result);
    } catch {
      if (id === pending.current) fail(true);
    }
  }
  return (
    <section className="chapter-copy" aria-label="Metrics inspector">
      <div className="min-w-0">
        <h2>Check a metrics sample</h2>
        <p>
          See which conditions match one scrape. Open a fresh PGArbor metrics
          response up to 64 KiB. This tab reads it locally. Keep tokens and
          configuration files out of the picker.
        </p>
        <details>
          <summary>Save a sample with curl</summary>
          <p>
            Use a dedicated token file and a new output path. Wait at least 15
            seconds between reads. This Bash command writes sample.prom in your
            current directory.
          </p>
          <Snippet language="sh" text={command} />
        </details>
        <label className="block font-semibold">
          Open metrics file
          <input
            type="file"
            className="mt-2 block w-full min-w-0 text-sm file:mr-2 file:rounded-lg file:bg-emerald-950 file:p-3 file:text-white"
            onChange={(e) => {
              const file = e.target.files?.[0];
              e.target.value = "";
              if (file) void open(file);
            }}
          />
        </label>
        {report !== example && (
          <button
            className="mt-4 underline"
            onClick={() => {
              pending.current++;
              fail(false);
              setReport(example);
            }}
          >
            Reset to example
          </button>
        )}
      </div>
      <div className="min-w-0 rounded-2xl border border-emerald-900/20 p-5">
        {report ? (
          <>
            <span className="kicker">
              {report === example ? "Example data" : "Local sample"}
            </span>
            <dl className="my-5 grid grid-cols-2 gap-4">
              {[
                ["SQL today", report.requests + " / " + report.limit],
                ["Apps at limit", report.exhausted + " / " + report.capped],
                [
                  "File usage",
                  ((report.file / report.capacity) * 100).toFixed(1) + "%",
                ],
                [
                  "Compute p95",
                  report.p95 === undefined ? "No timings" : report.p95 + " s",
                ],
              ].map(([key, value]) => (
                <div key={key}>
                  <dt className="text-sm">{key}</dt>
                  <dd className="break-words text-xl font-semibold">{value}</dd>
                </div>
              ))}
            </dl>
            <p>
              Compute timings cover {report.timed} of {report.count} retained
              requests in the last 15 minutes.
              {report.count === 240
                ? " The window is full. Earlier events may be missing."
                : ""}
            </p>
            <strong role="status">
              {report.alerts.length} matching{" "}
              {report.alerts.length === 1 ? "condition" : "conditions"}
            </strong>
            <ul className="my-3 grid gap-2">
              {report.alerts.map((alert) => (
                <li
                  className="rounded-lg bg-amber-50 p-3 text-sm text-amber-950"
                  key={alert}
                >
                  {alert}
                </li>
              ))}
            </ul>
            {!report.backup && <p>No backup connection configured.</p>}
            <small>
              A single sample cannot confirm delivery, scrape failures or
              sustained alerts. Expiry checks use your current clock.{" "}
              <Link href="/docs/platform/#send-alerts-to-slack-or-a-webhook">
                Review alert rules →
              </Link>
            </small>
          </>
        ) : error ? (
          <div role="alert">
            Could not read a complete PGArbor metrics response. Check the format
            and file size.
          </div>
        ) : (
          "Reading sample…"
        )}
      </div>
    </section>
  );
}
