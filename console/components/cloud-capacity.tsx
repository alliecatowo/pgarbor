// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { TrendingUp } from "lucide-react";
import { usageScenario } from "@/lib/usage-scenario";
import { Button } from "./ui/button";
import type { Usage } from "./cloud-usage";
import Plans from "./plans";

export default function CloudCapacity({ data }: { data: Usage }) {
  const [growth, scale] = useState(1);
  const report = usageScenario(data, growth);
  return (
    <section
      aria-label="Capacity planner"
      className="min-w-0 grid grid-cols-1 gap-3"
    >
      <div className="rounded-lg border p-3 grid gap-3">
        <strong className="flex items-center gap-2">
          <TrendingUp size={16} />
          Traffic scenario
        </strong>
        {report.days ? (
          <>
            <div
              role="group"
              aria-label="Traffic multiplier"
              className="flex gap-1 flex-wrap"
            >
              {[1, 2, 5, 10].map((n) => (
                <Button
                  key={n}
                  size="sm"
                  variant={growth === n ? "default" : "outline"}
                  aria-pressed={growth === n}
                  onClick={() => scale(n)}
                >
                  {n}×
                </Button>
              ))}
            </div>
            <div className="grid grid-cols-2 gap-2">
              <div>
                <span className="block text-xs">Requests in 30 days</span>
                <strong className="text-xl tabular-nums">
                  {report.projected?.toLocaleString()}
                </strong>
              </div>
              <div>
                <span className="block text-xs">Busiest day at {growth}×</span>
                <strong className="text-xl tabular-nums">
                  {report.peak.toLocaleString()}
                </strong>
                <small> / {data.daily_limit} free</small>
              </div>
            </div>
            <p className={report.over ? "text-amber-900" : "text-emerald-800"}>
              {report.over
                ? report.over +
                  " of " +
                  report.days +
                  " days would exceed the Free request limit."
                : "No sampled day exceeds the Free request limit at this volume."}
            </p>
            {!!report.capped && (
              <p>
                At least one day reached the cap. Requests turned away are
                missing from the estimate.
              </p>
            )}
            <small>
              {report.days} complete UTC days · {report.timed} of{" "}
              {report.requests} requests timed · {report.trafficDays} days of
              response tracking. Changing traffic resets your edits.
            </small>
          </>
        ) : (
          <p>
            No full UTC days yet. Enter monthly estimates below or return after
            a full day of tracking.
          </p>
        )}
        <small>
          We scale your average daily SQL elapsed time and response bytes to 30
          days. Missing timing leaves compute blank. Estimates exclude
          teammates’ activity and can miss late data.
        </small>
        <small>
          Starting values use one member, current projects and previews, and the
          highest retained storage seen now or in hourly samples. Adjust these
          separately for your team. Edits stay in this tab.
        </small>
      </div>
      <Plans key={growth} scenario={report.inputs} />
    </section>
  );
}
