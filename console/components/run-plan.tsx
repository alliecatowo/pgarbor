// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { scenario, type Calendar } from "@/lib/run-plan";
import { Input } from "./ui/input";
import { Button } from "./ui/button";

export function RunPlan({
  calendar,
  limit,
  apply,
}: {
  calendar: Calendar;
  limit: number | null;
  apply?: (n: number) => void;
}) {
  const { today, days, rate, sampleDays, month } = calendar;
  const [extra, setExtra] = useState("0");
  const [daily, setDaily] = useState<string | null>(null);
  const later = days - today;
  const perDay = later ? (daily ?? String(rate)) : "0";
  const valid = [extra, perDay].every(
    (n) =>
      n !== "" &&
      Number.isInteger(Number(n)) &&
      Number(n) >= 0 &&
      Number(n) <= 22320,
  );
  const { recorded, planned, total, used, overOn } = scenario(
    calendar,
    Number(extra),
    Number(perDay),
    limit,
  );
  const max = Math.max(total, limit ?? 0, 1);
  const y = (n: number) => 98 - (94 * n) / max;
  const x = (n: number) => (300 * n) / days;
  const points = (values: number[], offset: number) =>
    values.map((n, i) => x(offset + i) + "," + y(n)).join(" ");
  const anchor = x(calendar.cutoff) + "," + y(used);
  const actual = points(recorded.slice(0, -1), 0) + " " + anchor;
  return (
    <details className="rounded-lg border bg-muted/20 p-3">
      <summary className="cursor-pointer font-medium">
        Plan remaining runs
      </summary>
      <div className="mt-3 grid gap-3">
        <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
          <label className="grid gap-1">
            More runs today (UTC)
            <Input
              type="number"
              min={0}
              max={22320}
              step={1}
              value={extra}
              onChange={(e) => setExtra(e.target.value)}
            />
          </label>
          {later > 0 && (
            <label className="grid gap-1">
              Runs per day after today
              <Input
                type="number"
                min={0}
                max={22320}
                step={1}
                value={perDay}
                onChange={(e) => setDaily(e.target.value)}
              />
            </label>
          )}
        </div>
        {later > 0 && sampleDays > 0 && (
          <p className="text-muted-foreground">
            Daily average rounded up over {sampleDays} full UTC{" "}
            {sampleDays === 1 ? "day" : "days"}, including idle days · {rate}
            /day
            {daily !== null && (
              <button
                type="button"
                className="ml-2 underline"
                onClick={() => setDaily(null)}
              >
                Use average
              </button>
            )}
          </p>
        )}
        {!valid ? (
          <p role="alert">Enter whole numbers from 0 to 22,320.</p>
        ) : (
          <>
            <div aria-live="polite" className="space-y-1 tabular-nums">
              <p className="text-base font-semibold">
                {total.toLocaleString("en-US")} runs by month end
              </p>
              <p>
                {used} used + {extra} today + {later} × {perDay} per day
              </p>
              <p
                className={
                  limit !== null && total > limit
                    ? "text-destructive font-medium"
                    : ""
                }
              >
                {limit === null
                  ? "No monthly cap."
                  : limit === 0
                    ? "Server runs are paused."
                    : used > limit
                      ? "Already above the saved cap."
                      : overOn
                        ? `First over cap on ${overOn} UTC · ${total - limit} more ${total - limit === 1 ? "run" : "runs"} needed.`
                        : `${limit - total} left under the saved cap.`}
              </p>
            </div>
            <figure>
              <svg
                aria-hidden="true"
                viewBox="0 0 300 102"
                className="w-full h-28"
                preserveAspectRatio="none"
              >
                {[0, 0.5, 1].map((n) => (
                  <line
                    key={n}
                    x1={0}
                    x2={300}
                    y1={y(n * max)}
                    y2={y(n * max)}
                    stroke="currentColor"
                    opacity={0.12}
                  />
                ))}
                <polygon
                  points={actual + " " + x(calendar.cutoff) + ",98"}
                  className="fill-emerald-500/15"
                />
                <polyline
                  points={actual}
                  fill="none"
                  className="stroke-emerald-600"
                  strokeWidth="2"
                  vectorEffect="non-scaling-stroke"
                />
                <polyline
                  points={anchor + " " + points(planned.slice(1), today)}
                  fill="none"
                  className="stroke-sky-500"
                  strokeWidth="2"
                  strokeDasharray="4 3"
                  vectorEffect="non-scaling-stroke"
                />
                {limit !== null && (
                  <line
                    x1={0}
                    x2={300}
                    y1={y(limit)}
                    y2={y(limit)}
                    className="stroke-amber-600"
                    strokeDasharray="2 3"
                    vectorEffect="non-scaling-stroke"
                  />
                )}
              </svg>
              <div className="flex justify-between text-muted-foreground">
                <span>{month}-01</span>
                <span>
                  {month}-{days}
                </span>
              </div>
              <figcaption className="mt-2 flex flex-wrap gap-3">
                <span>
                  <b className="text-emerald-600">━</b> Used
                </span>
                <span>
                  <b className="text-sky-500">┄</b> Planned
                </span>
                {limit !== null && (
                  <span>
                    <b className="text-amber-600">···</b> Saved cap {limit}
                  </span>
                )}
              </figcaption>
            </figure>
            <details>
              <summary className="cursor-pointer">Daily totals (UTC)</summary>
              <table className="w-full tabular-nums text-right">
                <thead>
                  <tr>
                    <th className="text-left">Day</th>
                    <th>Used</th>
                    <th>Planned</th>
                    <th>To date</th>
                  </tr>
                </thead>
                <tbody>
                  {Array.from({ length: days }, (_, i) => (
                    <tr
                      key={i}
                      className={
                        i === today - 1 ? "font-semibold bg-muted" : ""
                      }
                    >
                      <th className="text-left" scope="row">
                        {i + 1}
                        {i === today - 1 ? " · Today" : ""}
                      </th>
                      <td>{calendar.actual[i] ?? "—"}</td>
                      <td>
                        {i < today - 1 ? "—" : i === today - 1 ? extra : perDay}
                      </td>
                      <td>
                        {i < today - 1
                          ? recorded[i + 1]
                          : planned[i - today + 2]}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </details>
            <p className="text-muted-foreground">
              This scenario counts requests before limits. Hourly limits still
              apply. Planning never starts a run or changes a cap.
            </p>
            {total > 22320 ? (
              <p>Above the largest monthly cap of 22,320.</p>
            ) : (
              apply &&
              total > 0 &&
              total !== limit && (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  className="justify-self-start"
                  onClick={() => apply(total)}
                >
                  Preview {total} as cap
                </Button>
              )
            )}
          </>
        )}
      </div>
    </details>
  );
}
