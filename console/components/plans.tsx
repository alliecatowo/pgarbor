"use client";
// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { useState } from "react";
import { ArrowUpRight, Layers3, RotateCcw } from "lucide-react";
import { Input } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import plans from "@/lib/plans.json";
import { level } from "@/lib/limits";

const fields = [
  ["members", "Organization members", 1],
  ["projects", "Projects", 1],
  ["previews", "Concurrent previews", 1],
  ["compute_hours", "Compute hours", 0.01],
  ["storage_gb", "Storage (GB)", 0.01],
  ["egress_gb", "Outbound (GB)", 0.01],
] as const;
type Metric = (typeof fields)[number][0];
type Values = Record<Metric, number | null>;
const defaults = {
  members: "1",
  projects: "2",
  previews: "3",
  compute_hours: "12",
  storage_gb: "1",
  egress_gb: "1",
};
const money = (cents: number) =>
  "$" + (cents / 100).toLocaleString("en-US", { maximumFractionDigits: 2 });
const display = (n: number) =>
  n > 0 && n < 0.001
    ? "<0.001"
    : n.toLocaleString("en-US", { maximumFractionDigits: 3 });

export default function Plans({
  observed,
  scenario,
}: {
  observed?: Values;
  scenario?: typeof defaults;
}) {
  const [annual, setAnnual] = useState(false);
  const [inputs, setInputs] = useState(scenario ?? defaults);
  const values = fields.map(([key, label, step]) => {
    const n = Number(inputs[key]);
    const valid =
      inputs[key] !== "" &&
      Number.isFinite(n) &&
      n >= (key === "members" ? 1 : 0) &&
      n <= 1000000 &&
      (step !== 1 || Number.isInteger(n));
    return {
      key,
      label,
      step,
      value: observed ? observed[key] : valid ? n : null,
    };
  });
  const options = (["builder", "team"] as const).map((id) => {
    const plan = plans[id];
    const metrics = values.map(({ key, label, value }) => ({
      key,
      label,
      value,
      cap: plan[key],
      status: level(value, plan[key]),
    }));
    return {
      id,
      plan,
      metrics,
      fits: metrics.every((m) => m.value !== null && m.value <= m.cap),
    };
  });
  const fit = options.find((o) => o.fits);
  const unknown = values.some((m) => m.value === null);
  return (
    <section
      aria-label="Plan comparison"
      className={
        scenario
          ? "min-w-0"
          : observed
            ? "mt-5 border-y py-5"
            : "panel p-4 sm:p-7"
      }
    >
      <div className="flex flex-wrap items-center gap-2">
        <h2>
          <Layers3 />{" "}
          {scenario
            ? "Compare proposed plans"
            : observed
              ? "Capacity today"
              : "Plan a shared workspace"}
        </h2>
        <Badge variant="secondary">Coming soon</Badge>
      </div>
      {!scenario && (
        <p className="my-3 max-w-2xl text-sm text-muted-foreground">
          {observed
            ? "Seats include everyone in this organization. Other meters cover your visible pilot teams only. Each active review link counts once, even across repositories."
            : "Start with a sample month. Change the numbers to see when a second developer or more parallel PRs would put you on Team. Your sandbox stays in this tab."}
        </p>
      )}
      {!observed && (
        <div className="my-5 grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {values.map(({ key, label, step, value }) => (
            <label key={key} className="space-y-1 text-xs font-medium">
              <span>{label}</span>
              <Input
                type="number"
                min={key === "members" ? 1 : 0}
                max={1000000}
                step={step === 1 ? 1 : "any"}
                aria-invalid={value === null}
                value={inputs[key]}
                onChange={(e) =>
                  setInputs({ ...inputs, [key]: e.target.value })
                }
              />
            </label>
          ))}
        </div>
      )}
      <div className="mb-4 flex flex-wrap items-center gap-2">
        <div
          className="inline-flex rounded-lg bg-muted p-1"
          role="group"
          aria-label="Price interval"
        >
          {["Monthly", "Yearly"].map((term, i) => (
            <Button
              key={term}
              size="sm"
              aria-pressed={annual === !!i}
              variant={annual === !!i ? "default" : "ghost"}
              onClick={() => setAnnual(!!i)}
            >
              {term}
            </Button>
          ))}
        </div>
        {!observed && (
          <Button
            size="sm"
            variant="ghost"
            onClick={() => {
              setInputs(scenario ?? defaults);
              setAnnual(false);
            }}
          >
            <RotateCcw />
            {scenario ? "Reset estimates" : "Reset example"}
          </Button>
        )}
      </div>
      <div className="grid min-w-0 gap-3 md:grid-cols-2">
        {options.map(({ id, plan, metrics }) => (
          <article
            key={id}
            className={
              "rounded-xl border p-4 " +
              (fit?.id === id ? "border-emerald-600 bg-emerald-50/40" : "")
            }
          >
            <div className="flex flex-wrap items-center justify-between gap-1">
              <strong>{id === "builder" ? "Builder" : "Team"}</strong>
              {fit?.id === id && (
                <Badge>{observed ? "Fits visible usage" : "Best fit"}</Badge>
              )}
            </div>
            <div className="my-2 text-xl font-semibold">
              {money(annual ? plan.year : plan.month)}
              <span className="text-sm font-normal">
                {" "}
                / {annual ? "year" : "month"}
              </span>
            </div>
            <p className="text-xs text-muted-foreground">
              {plan.retention_days} days of backups · Save{" "}
              {money(plan.month * 12 - plan.year)}{" "}
              {annual ? "per year" : "with yearly"}
            </p>
            <dl className="mt-5 space-y-3">
              {metrics.map(({ key, label, value, cap, status }) => (
                <div key={key}>
                  <div className="flex flex-wrap justify-between gap-1 text-xs">
                    <dt className="flex flex-wrap items-center gap-x-2">
                      {label}
                      {status !== "Available" && (
                        <span
                          className={
                            status === "Over limit"
                              ? "font-medium text-rose-800"
                              : "font-medium text-amber-800"
                          }
                        >
                          {status}
                        </span>
                      )}
                    </dt>
                    <dd className="font-medium tabular-nums">
                      {value === null ? "—" : display(value)} / {cap}
                    </dd>
                  </div>
                  <div
                    aria-hidden="true"
                    className="my-1 h-1.5 overflow-hidden rounded-full bg-slate-200"
                  >
                    <div
                      className={
                        "h-full rounded-full " +
                        (status === "Over limit"
                          ? "bg-rose-600"
                          : status === "Available"
                            ? "bg-emerald-600"
                            : "bg-amber-500")
                      }
                      style={{
                        width: Math.min(100, (100 * (value ?? 0)) / cap) + "%",
                      }}
                    />
                  </div>
                </div>
              ))}
            </dl>
          </article>
        ))}
      </div>
      <p className="mt-4 text-sm font-medium" role="status">
        {unknown
          ? observed
            ? "Build or SQL timing is incomplete. Plan fit is unknown."
            : scenario
              ? "Fill in missing estimates to compare plans. Use whole counts and at least one member."
              : "Enter valid amounts. Use whole counts and at least one member."
          : fit
            ? (fit.id === "builder" ? "Builder" : "Team") +
              " fits " +
              (observed ? "these measurements." : "this scenario.")
            : "Both plans would need more capacity."}{" "}
        $0 due today.
      </p>
      <p className="my-2 text-xs leading-relaxed text-muted-foreground">
        {observed &&
          "Projects count ready snapshots. Compute estimates combine successful builds and server SQL elapsed time, including failed runs. Storage uses snapshot size. Outbound traffic uses prepared downloads. Actual costs can differ. "}
        Proposed USD prices per workspace. Allowances reset monthly on either
        term. Checkout is disabled.
      </p>
      <a
        href="https://pgarbor.vercel.app/pricing/"
        target="_blank"
        rel="noreferrer"
        className="inline-flex items-center gap-1 text-sm font-medium underline"
      >
        Local license and hosted plans <ArrowUpRight size={14} />
      </a>
    </section>
  );
}
