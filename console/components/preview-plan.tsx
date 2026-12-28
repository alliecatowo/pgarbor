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
type Batch = {
  repository: string;
  name: string;
  head: string;
  files: { path: string; sql: string }[];
};
type Script = {
  ref?: { repository: string; name: string; head: string; path: string };
  name: string;
  sql: string;
  source?: string;
  url?: string;
};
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
  const [batches, load] = useState<Batch[]>();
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
  async function refresh() {
    lock(true);
    fail("");
    load(undefined);
    try {
      const response = await fetch("/api/free/previews/imports", {
        headers: { "x-workspace-owner": owner },
        cache: "no-store",
      });
      if (!response.ok) throw Error();
      load((await response.json()).imports);
    } catch {
      fail("Could not load PR files. Check your session and retry.");
    } finally {
      lock(false);
    }
  }
  function appendBatch(batch: Batch) {
    const next = [
      ...scripts,
      ...batch.files.map((f) => ({
        name: f.path,
        ref: {
          repository: batch.repository,
          name: batch.name,
          head: batch.head,
          path: f.path,
        },
        sql: f.sql,
        source:
          batch.repository +
          " #" +
          batch.name.slice(3) +
          " · " +
          batch.head.slice(0, 12),
        url:
          "https://github.com/" +
          batch.repository +
          "/blob/" +
          batch.head +
          "/" +
          f.path.split("/").map(encodeURIComponent).join("/"),
      })),
    ];
    if (next.length > 8 || next.reduce((n, f) => n + f.sql.length, 0) > 8192)
      return fail(
        "Remove files to fit the eight-file and 8,192-character limits.",
      );
    const links = next.flatMap((f) => (f.url ? [f.url] : []));
    if (new Set(links).size !== links.length)
      return fail("This commit already has a file in your batch.");
    update(next);
  }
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
            : {
                files: scripts.map((f) => f.sql),
                sources: scripts.some((f) => f.ref)
                  ? scripts.map((f) => f.ref ?? null)
                  : undefined,
              }),
        }),
      });
      if (response.status === 412)
        throw Error(
          "An import changed or expired. Remove the old files and refresh PR files before testing.",
        );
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
          if (!busy) {
            toggle(v);
            if (!v) load(undefined);
          }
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
            <Button
              variant="outline"
              disabled={busy}
              onClick={() => void refresh()}
            >
              {batches ? "Refresh PR files" : "Browse PR files"}
            </Button>
            {batches?.length === 0 && (
              <p role="status">
                No imported files.{" "}
                <a
                  className="underline"
                  href="/docs/platform/#import-files-from-github"
                  target="_blank"
                  rel="noreferrer"
                >
                  Set up GitHub imports
                </a>{" "}
                or add local files below.
              </p>
            )}
            {batches?.map((b) => (
              <div
                key={b.repository + b.name}
                className="min-w-0 rounded-lg border p-3"
              >
                <p className="break-all font-medium">
                  {b.repository} #{b.name.slice(3)}
                </p>
                <code className="block break-all text-xs text-muted-foreground">
                  {b.head}
                </code>
                <ul className="my-2">
                  {b.files.map((f) => (
                    <li className="break-all" key={f.path}>
                      {f.path}
                    </li>
                  ))}
                </ul>
                <Button
                  size="sm"
                  disabled={busy}
                  onClick={() => appendBatch(b)}
                >
                  Add files from #{b.name.slice(3)}
                </Button>
              </div>
            ))}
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
            {scripts.map(({ name, sql, source, url }, i) => (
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
                {url && (
                  <a
                    className="block break-all font-mono text-xs underline"
                    href={url}
                    target="_blank"
                    rel="noreferrer"
                  >
                    {source}
                  </a>
                )}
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
