// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { GitPullRequest } from "lucide-react";
import { Input } from "./ui/input";
import {
  workloadFields,
  additions,
  type Workload,
} from "@/lib/preview-workload";

export function PreviewWorkload({
  enabled,
  toggle,
  values,
  edit,
}: {
  enabled: boolean;
  toggle: (value: boolean) => void;
  values: Workload;
  edit: (value: Workload) => void;
}) {
  const extra = additions(values);
  return (
    <section
      aria-label="Pull request workload"
      className="mb-5 grid min-w-0 gap-3 rounded-xl border border-emerald-900/15 bg-emerald-50/50 p-4"
    >
      <label className="flex cursor-pointer items-center gap-2 font-medium">
        <GitPullRequest className="size-4 shrink-0" />
        Add a PR preview workload
        <input
          type="checkbox"
          className="ml-auto size-4 shrink-0 accent-emerald-800"
          checked={enabled}
          onChange={(e) => toggle(e.target.checked)}
        />
      </label>
      {enabled && (
        <>
          <p className="text-xs leading-relaxed">
            Model one database per additional pull request. Include retries and
            agent runs. Leave out work already counted above. Compute covers
            active build and SQL time.
          </p>
          <div className="grid min-w-0 gap-3 sm:grid-cols-2 lg:grid-cols-3">
            {workloadFields.map(([key, label, min]) => (
              <label
                key={key}
                className="grid min-w-0 gap-1 text-xs font-medium"
              >
                {label}
                <Input
                  type="number"
                  min={min}
                  max={key === "parallel" ? Number(values.prs) : 100000}
                  step="1"
                  value={values[key]}
                  onChange={(e) => edit({ ...values, [key]: e.target.value })}
                />
              </label>
            ))}
          </div>
          {extra ? (
            <div className="grid grid-cols-2 gap-3 rounded-lg bg-emerald-950 p-3 text-xs text-emerald-100 tabular-nums sm:grid-cols-4">
              {(
                [
                  ["Runs", extra.runs],
                  ["Compute hours", extra.compute_hours],
                  ["Peak GB", extra.storage_gb],
                  ["Outbound GB", extra.egress_gb],
                ] as const
              ).map(([label, value]) => (
                <div key={label} className="min-w-0 break-words">
                  {label}
                  <strong className="mt-1 block text-base text-white">
                    +
                    {value.toLocaleString("en-US", {
                      maximumFractionDigits: 5,
                    })}
                  </strong>
                </div>
              ))}
            </div>
          ) : (
            <p className="text-sm text-rose-800">
              Use whole numbers up to 100,000. Enter at least one PR, run and
              preview. Peak previews cannot exceed PRs.
            </p>
          )}
          <p className="text-xs text-muted-foreground">
            Peak storage counts one full copy per concurrent preview. Outbound
            counts each run. Monthly totals below include these additions.
          </p>
        </>
      )}
    </section>
  );
}
