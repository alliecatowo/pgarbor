// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Download, RotateCcw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { estimate, requirements } from "./evaluation";

const initial = [0, 1, 4];
export function Planner() {
  const [selected, select] = useState(initial);
  const [capacity, set] = useState<ReturnType<typeof estimate>>();
  const [error, fail] = useState(false);
  const [reading, lock] = useState(false);
  const chosen = requirements.filter((_, i) => selected.includes(i));
  const blockers = chosen.filter((r) => r.status === "Blocked");
  const pending = chosen.filter(
    (r) => r.status === "Needs setup" || r.status === "Needs agreement",
  );
  const tasks = chosen.filter((r) => r.status === "Try now");
  const gaps = capacity?.gaps ?? [];
  const decision = blockers.length
    ? "Hold rollout"
    : pending.length || gaps.length
      ? "Resolve open questions"
      : tasks.length
        ? "Plan a development trial"
        : "Choose requirements";
  function download() {
    const contents = [
      "# PGArbor evaluation",
      new Date().toISOString().slice(0, 10),
      "",
      decision,
      "Development preview only. Use synthetic data. Paid plans are proposals.",
      "",
      "## Capacity",
      capacity?.summary ?? "No pricing estimate included.",
      ...(capacity?.rows ?? []).map((r) => "- " + r.label + " · " + r.amount),
      ...gaps.map((g) => "- Capacity gap · " + g),
      "",
      ...chosen.flatMap((r) => [
        "## " + r.title + " · " + r.status,
        r.detail,
        new URL(r.path, "https://pgarbor.vercel.app").href,
        "",
      ]),
      "## Before expanding the trial",
      "- [ ] Assign an owner and record pass or fail for each check.",
      "- [ ] Confirm software rights, data handling and access boundaries.",
      "- [ ] Download test results and remove temporary access and projects.",
    ];
    const a = document.createElement("a");
    a.href = URL.createObjectURL(
      new Blob([contents.join("\n")], { type: "text/markdown" }),
    );
    a.download = "pgarbor-evaluation.md";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 5000);
  }
  return (
    <section
      id="evaluation"
      className="enterprise-plan"
      aria-label="Evaluation planner"
    >
      <fieldset>
        <legend>What does your team need?</legend>
        {requirements.map((r, i) => (
          <label key={r.title}>
            <input
              type="checkbox"
              checked={selected.includes(i)}
              onChange={(e) =>
                select(
                  e.target.checked
                    ? [...selected, i]
                    : selected.filter((n) => n !== i),
                )
              }
            />
            <span>{r.title}</span>
            <small data-level={r.status}>{r.status}</small>
          </label>
        ))}
      </fieldset>
      <div className="enterprise-output">
        <div className="price-model">
          <p className="model-title" role="status">
            {decision}
          </p>
          <div className="model-row">
            <span>Trial checks</span>
            <strong>{tasks.length}</strong>
          </div>
          <div className="model-row">
            <span>Prerequisites</span>
            <strong>{pending.length}</strong>
          </div>
          <div className="model-row">
            <span>Blocked requirements</span>
            <strong>{blockers.length}</strong>
          </div>
          <p>
            Include a{" "}
            <a href="/pricing/" target="_blank" rel="noopener">
              pricing estimate ↗
            </a>{" "}
            to compare your workload with proposed plans. Files stay in this
            tab.
          </p>
          <label className="estimate-input">
            Load estimate JSON
            <input
              type="file"
              accept=".json"
              disabled={reading}
              onChange={async (e) => {
                const file = e.target.files?.[0];
                e.target.value = "";
                if (!file) return;
                lock(true);
                fail(false);
                set(undefined);
                try {
                  if (file.size > 32768) throw Error();
                  set(estimate(await file.text()));
                } catch {
                  fail(true);
                } finally {
                  lock(false);
                }
              }}
            />
          </label>
          {error && (
            <p role="alert">
              Choose a valid PGArbor estimate up to 32 KiB. The previous
              estimate was cleared.
            </p>
          )}
          {capacity && (
            <div className="enterprise-estimate" aria-live="polite">
              <b>{capacity.summary}</b>
              {gaps.map((g) => (
                <p key={g}>{g}</p>
              ))}
              <button
                type="button"
                className="underline"
                onClick={() => set(undefined)}
              >
                Remove estimate
              </button>
            </div>
          )}
          <div className="mt-5 flex flex-wrap gap-2">
            <Button
              variant="secondary"
              disabled={!chosen.length || reading}
              onClick={download}
            >
              <Download />
              Download brief
            </Button>
            <Button
              variant="ghost"
              disabled={reading}
              onClick={() => {
                select(initial);
                set(undefined);
                fail(false);
              }}
            >
              <RotateCcw />
              Reset
            </Button>
          </div>
        </div>
      </div>
      <div className="enterprise-steps">
        {[...blockers, ...pending, ...tasks].map((r) => (
          <article key={r.title}>
            <b>{r.title}</b>
            <p>{r.detail}</p>
            <a href={r.path}>Review details →</a>
          </article>
        ))}
      </div>
    </section>
  );
}
