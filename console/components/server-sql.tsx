// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";

import { useRef, useState } from "react";
import { Server, Play, LoaderCircle } from "lucide-react";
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

export default function ServerSql({
  team,
  project,
}: {
  team: string;
  project: Project;
}) {
  const [sql, setSql] = useState(
    project.template === "orchard"
      ? "SELECT name, stock\nFROM varieties\nORDER BY stock DESC;"
      : "SELECT 42 AS answer;",
  );
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const [result, setResult] = useState<Result | null>(null);
  const [elapsed, setElapsed] = useState(0);
  const inflight = useRef<AbortController | null>(null);
  async function run(text: string) {
    if (inflight.current || !text.trim()) return;
    const controller = new AbortController();
    inflight.current = controller;
    setPending(true);
    setError("");
    setResult(null);
    const start = performance.now();
    try {
      const res = await fetch(
        "/api/teams/" +
          encodeURIComponent(team) +
          "/query?project=" +
          project.id,
        {
          method: "POST",
          body: text,
          headers: { "Content-Type": "text/plain;charset=UTF-8" },
          signal: AbortSignal.any([
            controller.signal,
            AbortSignal.timeout(26000),
          ]),
        },
      );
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
    }
  }
  return (
    <Dialog
      onOpenChange={(open) => {
        if (!open) {
          inflight.current?.abort();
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
            8 seconds · 100 rows shown · 30 runs per team per hour
          </span>
          <Button
            disabled={pending || !sql.trim()}
            onClick={() => void run(sql)}
          >
            {pending ? (
              <>
                <LoaderCircle className="animate-spin" />
                Running…
              </>
            ) : (
              <>
                <Play />
                Run SQL
              </>
            )}
          </Button>
        </div>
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
