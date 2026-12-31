"use client";
// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { useState } from "react";
import { ArrowUpRight, Layers3, RotateCcw } from "lucide-react";
import { Input } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import plans from "@/lib/plans.json";
import { PreviewWorkload } from "./preview-workload";
import { additions, sampleWorkload } from "@/lib/preview-workload";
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
  const [retention, setRetention] = useState("1");
  const [enabled, toggle] = useState(false);
  const [workload, edit] = useState(sampleWorkload);
  const extra = enabled ? additions(workload) : null;
  const baseline = fields.map(([key, label, step]) => {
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
  const days = Number(retention);
  const validDays =
    retention !== "" && Number.isInteger(days) && days >= 0 && days <= 1000000;
  const values: {
    key: Metric | "retention_days";
    label: string;
    value: number | null;
  }[] = baseline.map(({ key, label, value }) => {
    if (key === "projects" || key === "members" || !enabled)
      return { key, label, value };
    const total = value === null || !extra ? null : value + extra[key];
    // Avoid a spurious overage when decimal inputs add to an exact limit.
    return {
      key,
      label,
      value: total === null ? null : Number(total.toPrecision(15)),
    };
  });
  if (!observed)
    values.push({
      key: "retention_days",
      label: "Backup days",
      value: validDays ? days : null,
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
            : "Start with a sample month. Set your backup window and model additional pull requests to find the smallest plan that fits. Calculations stay in this tab."}
        </p>
      )}
      {!observed && (
        <div className="my-5 grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {baseline.map(({ key, label, step, value }) => (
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
          <label className="space-y-1 text-xs font-medium">
            <span>Backup days required</span>
            <Input
              type="number"
              min={0}
              step={1}
              max={1000000}
              aria-invalid={!validDays}
              value={retention}
              onChange={(e) => setRetention(e.target.value)}
            />
          </label>
        </div>
      )}
      {!observed && (
        <PreviewWorkload
          enabled={enabled}
          toggle={toggle}
          values={workload}
          edit={edit}
        />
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
              setRetention("1");
              toggle(false);
              edit(sampleWorkload);
            }}
          >
            <RotateCcw />
            {scenario ? "Reset estimates" : "Reset example"}
          </Button>
        )}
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
      {fit?.id === "team" && !observed && (
        <p className="mt-1 text-xs">
          Above Builder limits ·{" "}
          {options[0].metrics
            .filter((m) => m.status === "Over limit")
            .map((m) => m.label)
            .join(", ")}
        </p>
      )}
      {!observed && !unknown && (
        <div className="my-3 flex flex-wrap items-center justify-between gap-3 rounded-lg border p-3 text-sm">
          <div className="min-w-0 flex-1 basis-56">
            {fit ? (
              <>
                <strong>
                  {money(annual ? fit.plan.year : fit.plan.month * 12)} for 12
                  months
                </strong>
                <p className="text-xs">
                  {annual ? "One annual payment" : "12 monthly payments"} ·{" "}
                  {money((annual ? fit.plan.year : fit.plan.month * 12) / 12)}{" "}
                  per month on average
                </p>
              </>
            ) : (
              <p>
                Above Team limits ·{" "}
                {options[1].metrics
                  .filter((m) => m.status === "Over limit")
                  .map((m) => m.label)
                  .join(", ")}
              </p>
            )}
          </div>
          <Button
            variant="outline"
            type="button"
            onClick={() => {
              const estimate = {
                version: 1,
                proposed: true,
                currency: "USD",
                term: annual ? "year" : "month",
                baseline: Object.fromEntries(
                  baseline.map((m) => [m.key, m.value]),
                ),
                additionalPreviews: enabled
                  ? { inputs: workload, totals: extra }
                  : null,
                requirements: Object.fromEntries(
                  values.map((m) => [m.key, m.value]),
                ),
                recommended: fit?.id ?? null,
                twelveMonthCents: fit
                  ? annual
                    ? fit.plan.year
                    : fit.plan.month * 12
                  : null,
                plans: options.map((o) => ({
                  id: o.id,
                  proposal: o.plan,
                  exceeded: o.metrics
                    .filter((m) => m.status === "Over limit")
                    .map((m) => m.key),
                })),
              };
              const a = document.createElement("a");
              a.href = URL.createObjectURL(
                new Blob([JSON.stringify(estimate, null, 2)], {
                  type: "application/json",
                }),
              );
              a.download = "pgarbor-estimate.json";
              a.click();
              setTimeout(() => URL.revokeObjectURL(a.href), 5000);
            }}
          >
            Download estimate
          </Button>
        </div>
      )}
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
      <p className="my-2 text-xs leading-relaxed text-muted-foreground">
        {observed &&
          "Projects count ready snapshots. Compute estimates combine successful builds and server SQL elapsed time, including failed runs. Storage uses snapshot size. Outbound traffic uses prepared downloads. Actual costs can differ. "}
        Proposed USD prices per workspace. Compute and outbound allowances reset
        monthly on either term. Checkout is disabled.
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
