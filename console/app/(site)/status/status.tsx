// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useState } from "react";
import {
  keys,
  checkEvents,
  samplesCsv,
  type Service,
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
      <div id="check-history" className="service-note" role="status">
        {report === undefined
          ? "Loading checks…"
          : report
            ? "Unknown · Waiting for the first scheduled check."
            : "Unknown · Check history is unavailable. Retrying in one minute."}
      </div>
    );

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
      <div className="scroll-mt-24" id="check-history">
        <History report={report} />
      </div>
    </>
  );
}
function History({ report }: { report: Report }) {
  const [filter, select] = useState<Service | "all">("all");
  const [limit, expand] = useState(10);
  const [copyLabel, setCopyLabel] = useState("Copy feed URL");
  useEffect(() => {
    if (location.hash === "#check-history")
      document.getElementById("check-history")?.scrollIntoView();
  }, []);
  const events = checkEvents(report).filter(
    (e) =>
      filter === "all" || !e.affected.length || e.affected.includes(filter),
  );
  function download() {
    const url = URL.createObjectURL(
      new Blob([samplesCsv(report)], { type: "text/csv;charset=utf-8" }),
    );
    const a = document.createElement("a");
    a.href = url;
    a.download = "pgarbor-checks.csv";
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 30000);
  }
  return (
    <section className="chapter-copy">
      <div>
        <h2>Check history</h2>
        <p>
          {report.samples.length} samples since{" "}
          {time(report.samples.at(-1)!.checked)} UTC. The monitor retains up to
          seven days.
        </p>
        <p>
          Follow failures, the first passing check after a failure and gaps
          longer than 15 minutes. These times describe observations. They cannot
          establish when an outage began or ended.
        </p>
        <p>
          Add the{" "}
          <a href="/status.atom" type="application/atom+xml">
            Atom feed
          </a>{" "}
          to your reader to follow all services.
        </p>
        <div className="mb-4">
          <button
            className="history-download"
            onClick={async () => {
              try {
                await navigator.clipboard.writeText(
                  "https://pgarbor.vercel.app/status.atom",
                );
                setCopyLabel("Feed URL copied");
              } catch {
                setCopyLabel("Copy the Atom link above");
              }
            }}
          >
            {copyLabel}
          </button>
        </div>
        <button className="history-download" onClick={download}>
          Download all samples (CSV)
        </button>
        <p className="service-key">
          1 = passed · 0 = failed. Missing samples have no row.
        </p>
      </div>
      <div>
        <label className="history-filter">
          Show events for
          <select
            value={filter}
            onChange={(e) => {
              select(e.target.value as Service | "all");
              expand(10);
            }}
          >
            <option value="all">All services</option>
            {keys.map((k) => (
              <option key={k} value={k}>
                {services[k][0]}
              </option>
            ))}
          </select>
        </label>
        <p role="status">
          {events.length
            ? events.length +
              (events.length === 1
                ? " event · showing latest "
                : " events · showing latest ") +
              Math.min(limit, events.length)
            : "No failures or monitoring gaps in the available samples."}
        </p>
        <ol className="check-events">
          {events.slice(0, limit).map((e) => (
            <li key={e.at + e.kind} data-kind={e.kind}>
              <div>
                <strong>{e.title}</strong>
                <time dateTime={new Date(e.at * 1000).toISOString()}>
                  {time(e.at)} UTC
                </time>
              </div>
              {e.detail}
            </li>
          ))}
        </ol>
        {limit < events.length && (
          <button
            className="history-download"
            onClick={() => expand(limit + 20)}
          >
            Show more events
          </button>
        )}
      </div>
    </section>
  );
}
