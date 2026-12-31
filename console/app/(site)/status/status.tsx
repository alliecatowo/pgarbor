// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useState } from "react";
import {
  keys,
  services,
  summarize,
  validate,
  type Report,
} from "@/lib/service-status";
const time = (seconds: number) =>
  new Date(seconds * 1000).toISOString().slice(0, 16).replace("T", " ");
export function Status() {
  const [report, setReport] = useState<Report | null>();
  const [index, setIndex] = useState(23);
  useEffect(() => {
    let controller: AbortController;
    async function update() {
      controller?.abort();
      const current = (controller = new AbortController());
      const timeout = setTimeout(() => current.abort(), 12000);
      try {
        const response = await fetch("/api/free/status", {
          credentials: "omit",
          cache: "no-store",
          signal: current.signal,
        });
        if (!response.ok) throw Error();
        const next = validate(await response.json());
        if (!current.signal.aborted) setReport(next);
      } catch {
        if (current === controller) setReport(null);
      } finally {
        clearTimeout(timeout);
      }
    }
    void update();
    const timer = setInterval(visible, 60000);
    function visible() {
      if (!document.hidden) void update();
    }
    document.addEventListener("visibilitychange", visible);
    return () => {
      clearInterval(timer);
      document.removeEventListener("visibilitychange", visible);
      controller.abort();
    };
  }, []);
  const last = report?.samples[0];
  if (!report || !last)
    return (
      <div className="service-note" role="status">
        {report === undefined
          ? "Loading checks…"
          : report
            ? "Unknown · Waiting for the first scheduled check."
            : "Unknown · Check history is unavailable. Retrying in one minute."}
      </div>
    );
  const misses = report.samples.filter((s) => keys.some((key) => s[key] === 0));
  return (
    <>
      <div className="service-note">
        Latest sample · {time(last.checked)} UTC{" "}
        <a href="/api/free/status" target="_blank" rel="noopener">
          JSON ↗
        </a>
      </div>
      <div className="service-list">
        {keys.map((key) => {
          const { state, hours } = summarize(report, key);

          const hour = hours[index];
          return (
            <section key={key}>
              <div className="service-title">
                <h2>{services[key][0]}</h2>
                <b data-state={state}>{state}</b>
              </div>
              <p>{services[key][1]}</p>
              <div
                className="service-bars"
                role="group"
                aria-label={services[key][0] + " hourly history"}
              >
                {hours.map((h, i) => (
                  <button
                    type="button"
                    key={i}
                    aria-pressed={i === index}
                    aria-label={
                      time(h.start) +
                      " UTC, " +
                      h.count +
                      " checks, " +
                      h.failed +
                      " failed"
                    }
                    data-result={
                      h.failed
                        ? "failed"
                        : h.count >= 6
                          ? "passed"
                          : h.count
                            ? "partial"
                            : "none"
                    }
                    onClick={() => setIndex(i)}
                  />
                ))}
              </div>
              <div className="service-range">
                <span>24 hours ago</span>
                <span>Now</span>
              </div>
              <p aria-live="polite">
                {time(hour.start)} – {time(hour.start + 3600).slice(-5)} ·{" "}
                {hour.count
                  ? hour.count + " checks, " + hour.failed + " failed"
                  : "No samples"}
              </p>
            </section>
          );
        })}
      </div>
      <p className="service-key">
        Select an hour to inspect it. Green means six or more passing checks.
        Stripes show fewer passes. Red indicates a failure. Gray means no data.
      </p>
      <section className="chapter-copy">
        <h2>Failed checks</h2>
        <div>
          <p>
            {report.samples.length} samples available in the last seven days.
            Earliest sample at{" "}
            {time(report.samples[report.samples.length - 1].checked)} UTC.
          </p>
          {!misses.length ? (
            <p>No failures in the available samples.</p>
          ) : (
            <>
              <p>
                {misses.length} samples with failures. Showing the latest{" "}
                {Math.min(misses.length, 10)}.
              </p>
              <ul>
                {misses.slice(0, 10).map((s) => (
                  <li key={s.checked}>
                    {time(s.checked)} ·{" "}
                    {keys
                      .filter((k) => !s[k])
                      .map((k) => services[k][0])
                      .join(", ")}
                  </li>
                ))}
              </ul>
            </>
          )}
        </div>
      </section>
    </>
  );
}
