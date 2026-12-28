// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useState } from "react";
import { ArrowUp, ArrowDown, Layers, Trash2 } from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
type Script = { name: string; sql: string };
type Tested = {
  candidate: string;
  expires: number;
  steps: string[][];
  before: number;
  after: number;
};

export function PreviewPlan({
  owner,
  preview,
  label,
  branch,
  revision,
  disabled,
  onBudget,
  onSaved,
}: {
  owner: string;
  preview: string;
  label: string;
  branch: string;
  revision: number;
  disabled: boolean;
  onBudget: (remaining: number) => void;
  onSaved: (revision: number) => void;
}) {
  const [open, toggle] = useState(false);
  const [scripts, set] = useState<Script[]>([]);
  const [tested, stage] = useState<Tested>();
  const [error, fail] = useState("");
  const [busy, lock] = useState(false);
  useEffect(() => {
    if (!tested) return;
    const timer = setTimeout(
      () => {
        stage(undefined);
        fail("Test expired. Run the files again to save.");
      },
      Math.max(0, tested.expires * 1000 - Date.now()),
    );
    return () => clearTimeout(timer);
  }, [tested]);
  function update(next: Script[]) {
    stage(undefined);
    fail("");
    set(next);
  }
  async function add(files: File[]) {
    if (!files.length || busy) return;
    lock(true);
    try {
      if (files.length + scripts.length > 8)
        throw Error("Choose up to eight files.");
      const next = [...scripts];
      for (const file of files) {
        if (!/\.sql$/i.test(file.name) || file.size > 32768)
          throw Error("Choose SQL files up to 32 KiB each.");
        const sql = new TextDecoder("utf-8", { fatal: true }).decode(
          await file.arrayBuffer(),
        );
        if (/[\u202a-\u202e\u2066-\u2069]/u.test(file.name + sql))
          throw Error(
            "Remove bidirectional controls from file names and SQL before review.",
          );
        if (!sql.trim() || sql.includes("\0"))
          throw Error("Choose nonempty UTF-8 SQL files.");
        next.push({ name: file.name, sql });
      }
      if (next.reduce((sum, f) => sum + f.sql.length, 0) > 8192)
        throw Error("Keep the batch at 8,192 characters or fewer.");
      update(next);
    } catch (e) {
      fail(e instanceof Error ? e.message : "Could not read these files.");
    } finally {
      lock(false);
    }
  }
  function move(i: number, j: number) {
    const next = [...scripts];
    next.splice(j, 0, ...next.splice(i, 1));
    update(next);
  }
  async function submit() {
    if (busy || !scripts.length) return;
    if (
      tested &&
      !confirm(
        "Save this tested result to " +
          label +
          " / " +
          branch +
          "? This ends reviews and clears feedback. Preview saves have no undo.",
      )
    )
      return;
    lock(true);
    fail("");
    try {
      const response = await fetch("/api/free/previews/migrate", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "x-workspace-owner": owner,
          "x-revision": String(revision),
        },
        body: JSON.stringify({
          preview,
          branch,
          ...(tested
            ? { candidate: tested.candidate }
            : { files: scripts.map((f) => f.sql) }),
        }),
      });
      if (response.status === 409) {
        stage(undefined);
        throw Error(
          "This test or preview changed or expired. Reopen the preview and test again.",
        );
      }
      if (response.status === 429)
        throw Error(
          "Request limit reached. Check your daily budget or retry later.",
        );
      if ([400, 413].includes(response.status))
        throw Error(
          "Check file contents and branch name. The request limit is 32 KiB.",
        );
      if (!response.ok && response.status !== 422)
        throw Error(
          tested
            ? "Save unconfirmed. Reopen the preview to check its revision."
            : "Test unavailable. Try again later.",
        );
      const data = await response.json();
      if (typeof data.remaining === "number") onBudget(data.remaining);
      if (data.error) throw Error(data.error);
      if (tested) {
        toggle(false);
        onSaved(data.revision);
      } else stage(data);
    } catch (e) {
      fail(
        e instanceof Error
          ? e.message
          : "Request failed. Check the preview before retrying.",
      );
    } finally {
      lock(false);
    }
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled}
        onClick={() => toggle(true)}
      >
        <Layers />
        Migrations
      </Button>
      <Dialog
        open={open}
        onOpenChange={(v) => {
          if (!busy) toggle(v);
        }}
      >
        <DialogContent className="max-h-[90dvh] overflow-y-auto grid-cols-1 sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>Test migrations</DialogTitle>
            <DialogDescription className="break-all">
              {label} / {branch} · revision {revision}
            </DialogDescription>
          </DialogHeader>
          <div className="grid gap-2 text-sm">
            <p>
              Check the order and read each file before testing. One request
              runs the batch on a private copy. Your source stays unchanged.
            </p>
            <label className="grid gap-2 font-medium">
              Add SQL files
              <Input
                type="file"
                multiple
                accept=".sql"
                disabled={busy || scripts.length === 8}
                onChange={(e) => {
                  void add(Array.from(e.target.files ?? []));
                  e.target.value = "";
                }}
              />
            </label>
            <p className="text-xs text-muted-foreground">
              Up to 8 files · 16 statements · 8,192 characters total
            </p>
          </div>
          <ol className="grid min-w-0 gap-2">
            {scripts.map(({ name, sql }, i) => (
              <li key={i + name} className="min-w-0 rounded-lg border p-3">
                <div className="flex flex-wrap items-center gap-1">
                  <strong className="min-w-24 flex-1 break-all text-sm">
                    {i + 1}. {name}
                  </strong>
                  <Button
                    size="icon"
                    variant="ghost"
                    disabled={busy || !i}
                    aria-label={"Move file " + (i + 1) + " up"}
                    onClick={() => move(i, i - 1)}
                  >
                    <ArrowUp />
                  </Button>
                  <Button
                    size="icon"
                    variant="ghost"
                    disabled={busy || i === scripts.length - 1}
                    aria-label={"Move file " + (i + 1) + " down"}
                    onClick={() => move(i, i + 1)}
                  >
                    <ArrowDown />
                  </Button>
                  <Button
                    size="icon"
                    variant="ghost"
                    disabled={busy}
                    aria-label={"Remove file " + (i + 1)}
                    onClick={() => update(scripts.filter((_, j) => i !== j))}
                  >
                    <Trash2 />
                  </Button>
                </div>
                <details>
                  <summary className="cursor-pointer text-sm text-muted-foreground">
                    Inspect SQL
                  </summary>
                  <pre className="mt-2 max-h-56 overflow-auto rounded bg-muted p-3 text-xs whitespace-pre-wrap break-all">
                    {sql}
                  </pre>
                </details>
                {tested && (
                  <p className="mt-2 break-all font-mono text-xs text-emerald-600">
                    {tested.steps[i].join(" · ")}
                  </p>
                )}
              </li>
            ))}
          </ol>
          {tested && (
            <div role="status" className="rounded-lg bg-muted p-3 text-sm">
              <strong>
                Test passed · {tested.before.toLocaleString()} →{" "}
                {tested.after.toLocaleString()} bytes
              </strong>
              <p>
                Save this exact copy by{" "}
                {new Date(tested.expires * 1000).toLocaleTimeString()}. A new
                successful test on any preview replaces it.
              </p>
            </div>
          )}
          {error && (
            <p role="alert" className="break-words text-sm text-destructive">
              {error}
            </p>
          )}
          <Button
            disabled={!scripts.length || busy}
            onClick={() => void submit()}
          >
            {busy ? "Working…" : tested ? "Save tested result" : "Test files"}
          </Button>
        </DialogContent>
      </Dialog>
    </>
  );
}
