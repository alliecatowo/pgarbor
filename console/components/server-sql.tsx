// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";

import { useEffect, useRef, useState } from "react";
import useSWR, { useSWRConfig } from "swr";
import { usageKey } from "./usage";
import type { RunBudget } from "@/lib/server-sql";
import { level } from "@/lib/limits";
import { Server, Play, Square, LoaderCircle, RefreshCw } from "lucide-react";
import { Input } from "./ui/input";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "./ui/dialog";
import Editor from "./editor";
import ResultView, { type Result } from "./result-view";
import type { Project } from "./projects";

function MonthlyLimit({
  month,
  url,
  refresh,
  setMessage,
}: {
  month: RunBudget["monthly"];
  url: string;
  refresh: () => Promise<unknown>;
  setMessage: (text: string) => void;
}) {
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
      {month.editable && (
        <details>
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

export default function ServerSql({
  team,
  project,
  org,
  user,
}: {
  org: string;
  user: string;
  team: string;
  project: Project;
}) {
  const { mutate: refresh } = useSWRConfig();
  const [open, setOpen] = useState(false);
  const url =
    "/api/teams/" + encodeURIComponent(team) + "/query?project=" + project.id;
  const {
    data,
    error: budgetError,
    mutate,
    isValidating,
  } = useSWR<RunBudget>(
    open ? [url, org, user] : null,
    async () => {
      const response = await fetch(url, { cache: "no-store" });
      if (!response.ok) throw Error("Run allowance unavailable");
      return response.json();
    },
    {
      dedupingInterval: 0,
      refreshInterval: (d) => Math.min(30000, (d?.waitSeconds ?? 30) * 1000),
      shouldRetryOnError: false,
    },
  );
  const budget = budgetError ? undefined : data;
  const hourlyFull = !!budget && budget.used >= budget.limit;
  const full =
    hourlyFull ||
    !!(
      budget &&
      budget.monthly.limit !== null &&
      budget.monthly.used >= budget.monthly.limit
    );
  const warning = budget && level(budget.used, budget.limit) === "Near limit";
  const [sql, setSql] = useState(
    project.template === "orchard"
      ? "SELECT name, stock\nFROM varieties\nORDER BY stock DESC;"
      : "SELECT 42 AS answer;",
  );
  const [pending, setPending] = useState(false);
  const [stopped, setStopped] = useState(false);
  const [error, setError] = useState("");
  const [limitError, setLimitError] = useState("");
  const [result, setResult] = useState<Result | null>(null);
  const [elapsed, setElapsed] = useState(0);
  const inflight = useRef<AbortController | null>(null);
  useEffect(() => () => inflight.current?.abort(), []);
  async function run(text: string) {
    if (!budget || full || inflight.current || !text.trim()) return;
    const controller = new AbortController();
    inflight.current = controller;
    setPending(true);
    setStopped(false);
    setError("");
    setResult(null);
    const start = performance.now();
    try {
      const res = await fetch(url, {
        method: "POST",
        body: text,
        headers: { "Content-Type": "text/plain;charset=UTF-8" },
        signal: AbortSignal.any([
          controller.signal,
          AbortSignal.timeout(26000),
        ]),
      });
      const body = await res.json().catch(() => null);
      if (controller.signal.aborted) return;
      if (!res.ok || !body?.rows)
        setError(
          body?.message ||
            "Server query unavailable. Check team access and sign in again.",
        );
      else setResult(body);
    } catch {
      if (controller.signal.aborted) return;
      setError(
        "No response from the runner. Check project activity before retrying.",
      );
    } finally {
      setElapsed(Math.round(performance.now() - start));
      inflight.current = null;
      setPending(false);
      void mutate();
      void refresh(usageKey(org, user));
      void refresh(usageKey(org, user, "previous"));
    }
  }
  return (
    <Dialog
      open={open}
      onOpenChange={(open) => {
        setOpen(open);
        if (!open) {
          setLimitError("");
          inflight.current?.abort();
          setStopped(false);
          setResult(null);
          setError("");
        }
      }}
    >
      <DialogTrigger render={<Button variant="outline" />}>
        <Server />
        Run on server
      </DialogTrigger>
      <DialogContent className="max-h-[90dvh] overflow-y-auto sm:max-w-3xl [&>*]:min-w-0">
        <DialogHeader>
          <DialogTitle className="break-words pr-6">
            Server SQL · {project.name}
          </DialogTitle>
          <DialogDescription>
            Each run sends SQL to your private server and starts from a fresh
            snapshot. Writes disappear when the run ends. Only the last
            statement’s result is shown.
          </DialogDescription>
        </DialogHeader>
        <div className="rounded-lg border bg-muted/20 px-3 py-2 text-xs">
          <div className="flex items-center justify-between gap-2">
            <span className="font-medium" aria-live="polite">
              {budget
                ? `${budget.limit - budget.used} of ${budget.limit} team runs left`
                : budgetError
                  ? "Run allowance unavailable"
                  : "Checking team allowance…"}
            </span>
            <Button
              variant="ghost"
              size="icon-sm"
              aria-label="Refresh run allowance"
              disabled={isValidating}
              onClick={() => void mutate()}
            >
              <RefreshCw className={isValidating ? "animate-spin" : ""} />
            </Button>
          </div>
          {budget && (
            <>
              <div
                className="my-1 h-1 overflow-hidden rounded bg-muted"
                role="meter"
                aria-label="Team runs used"
                aria-valuenow={budget.used}
                aria-valuemin={0}
                aria-valuemax={budget.limit}
              >
                <div
                  className={
                    hourlyFull
                      ? "h-full bg-destructive"
                      : warning
                        ? "h-full bg-amber-600"
                        : "h-full bg-emerald-600"
                  }
                  style={{ width: (100 * budget.used) / budget.limit + "%" }}
                />
              </div>
              <p className="mt-2 text-muted-foreground">
                {hourlyFull ? "Limit reached. " : warning ? "Near limit. " : ""}
                Rolling hour · Failed attempts count.
                {budget.nextAt && (
                  <>
                    {" "}
                    Next slot at{" "}
                    <time dateTime={budget.nextAt}>
                      {new Date(budget.nextAt).toISOString().slice(11, 19)} UTC
                    </time>
                    .
                  </>
                )}
              </p>
              <MonthlyLimit
                key={budget.monthly.revision}
                month={budget.monthly}
                url={url}
                refresh={() => mutate()}
                setMessage={setLimitError}
              />
              {limitError && <p role="alert">{limitError}</p>}
            </>
          )}
        </div>
        <div className="overflow-hidden rounded-lg border">
          <Editor
            value={sql}
            onChange={setSql}
            onRun={run}
            schema={
              project.template === "orchard"
                ? { varieties: ["id", "name", "stock"] }
                : {}
            }
          />
        </div>
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="text-xs text-muted-foreground">
            8 seconds · 100 rows shown
          </span>
          <div className="flex flex-wrap items-center gap-2">
            {pending && (
              <Button
                variant="outline"
                onClick={() => {
                  inflight.current?.abort();
                  setStopped(true);
                }}
              >
                <Square /> Stop query
              </Button>
            )}
            <Button
              disabled={pending || !budget || full || !sql.trim()}
              onClick={() => void run(sql)}
            >
              {pending ? (
                <>
                  <LoaderCircle className="animate-spin" /> Running…
                </>
              ) : (
                <>
                  <Play /> Run SQL
                </>
              )}
            </Button>
          </div>
        </div>
        {stopped && (
          <p role="status" className="text-sm text-muted-foreground">
            Stop requested. An accepted run still counts toward the team
            allowance.
          </p>
        )}
        {error && (
          <p
            role="alert"
            className="break-words rounded-lg bg-destructive/10 p-3 text-destructive"
          >
            {error}
          </p>
        )}
        {result && (
          <div className="space-y-2 overflow-auto">
            <p role="status" className="text-xs font-medium tabular-nums">
              {result.tag} · {elapsed} ms
              {result.total > result.rows.length && " · Showing first 100 rows"}
            </p>
            {result.columns.length > 0 && <ResultView result={result} />}
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
