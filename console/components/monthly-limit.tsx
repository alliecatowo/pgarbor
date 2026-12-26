// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { RunPlan } from "./run-plan";
import type { Calendar } from "@/lib/run-plan";
import { useRef, useState } from "react";
import type { RunBudget } from "@/lib/server-sql";
import { level } from "@/lib/limits";
import { Input } from "./ui/input";
import { Button } from "./ui/button";

export function MonthlyLimit({
  calendar,
  month,
  url,
  refresh,
  setMessage,
}: {
  calendar?: Calendar;
  month: RunBudget["monthly"];
  url: string;
  refresh: () => Promise<unknown>;
  setMessage: (text: string) => void;
}) {
  const editor = useRef<HTMLDetailsElement>(null);
  const [draft, setDraft] = useState(String(month.limit ?? ""));
  const [saving, setSaving] = useState(false);
  const { limit, used } = month;
  const full = limit !== null && used >= limit;
  const warn = limit !== null && level(used, limit) === "Near limit";
  async function save(next: number | null) {
    if (saving) return;
    setSaving(true);
    setMessage("");
    try {
      const response = await fetch(url, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ limit: next, revision: month.revision }),
      });
      if (response.status === 409)
        setMessage("The team limit changed. Check the latest setting.");
      else if (!response.ok)
        setMessage(
          "Could not update the limit. Check team access and refresh.",
        );
      await refresh();
    } catch {
      setMessage("Refresh to check whether the limit changed.");
    } finally {
      setSaving(false);
    }
  }
  return (
    <div className="mt-3 border-t pt-3 space-y-2">
      <div
        className="flex flex-wrap justify-between gap-2 font-medium"
        aria-live="polite"
      >
        <span>Monthly team runs</span>
        <span className="tabular-nums">
          {limit === null
            ? used + " used · No monthly cap"
            : limit === 0
              ? used + " used · Paused"
              : used + " of " + limit + " used"}
        </span>
      </div>
      {limit !== null && limit > 0 && (
        <div className="h-1 overflow-hidden rounded bg-muted">
          <div
            className={
              full
                ? "h-full bg-destructive"
                : warn
                  ? "h-full bg-amber-600"
                  : "h-full bg-emerald-600"
            }
            style={{ width: Math.min(100, (100 * used) / limit) + "%" }}
          />
        </div>
      )}
      <p className="text-muted-foreground">
        {limit === 0
          ? "An organization owner can resume server runs. "
          : full
            ? "Monthly cap reached. "
            : warn
              ? "Near monthly cap. "
              : ""}
        All projects · Usage resets {month.reset.slice(0, 10)} UTC. Downloads
        stay available.
      </p>
      {calendar && (
        <RunPlan
          key={calendar.today}
          calendar={calendar}
          limit={limit}
          apply={
            month.editable && !saving
              ? (n) => {
                  setDraft(String(n));
                  if (editor.current) {
                    editor.current.open = true;
                    editor.current.querySelector("input")?.focus();
                  }
                }
              : undefined
          }
        />
      )}
      {month.editable && (
        <details ref={editor}>
          <summary className="cursor-pointer font-medium underline underline-offset-4">
            Manage monthly cap
          </summary>
          <form
            className="mt-2 space-y-2"
            onSubmit={(e) => {
              e.preventDefault();
              void save(Number(draft));
            }}
          >
            <label className="grid gap-1">
              Runs per month
              <Input
                type="number"
                min={0}
                max={22320}
                step={1}
                required
                value={draft}
                onChange={(e) => setDraft(e.target.value)}
                disabled={saving}
              />
            </label>
            <p>
              Applies immediately to everyone on this team and repeats each
              month. Enter 0 to pause new runs. Existing usage still counts.
            </p>
            {draft !== "" &&
              Number.isInteger(Number(draft)) &&
              Number(draft) >= 0 &&
              Number(draft) <= 22320 &&
              Number(draft) !== limit && (
                <p role="status" className="font-medium">
                  {Number(draft) === 0
                    ? "Saving pauses new runs until you change the cap."
                    : Number(draft) <= used
                      ? "Saving blocks new runs for the rest of this month."
                      : Number(draft) -
                        used +
                        " monthly runs would remain at current usage."}
                </p>
              )}
            <div className="flex gap-2 flex-wrap">
              <Button
                size="sm"
                disabled={saving || draft === "" || Number(draft) === limit}
                type="submit"
              >
                {Number(draft) === 0 && draft !== ""
                  ? "Pause runs"
                  : "Save cap"}
              </Button>
              {limit !== null && (
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  disabled={saving}
                  onClick={() => void save(null)}
                >
                  Remove cap
                </Button>
              )}
            </div>
          </form>
        </details>
      )}
    </div>
  );
}
