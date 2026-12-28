// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { startWorker } from "@/lib/browser-engine";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
import type { Result } from "./result-view";

export type Recovery = {
  revision: number;
  read: () => Promise<ArrayBuffer>;
  save: (image: ArrayBuffer) => Promise<number>;
};
type Candidate = {
  image: ArrayBuffer;
  active: string;
  sql: string;
  result: Result;
};

async function inspect<T>(job: object): Promise<T> {
  const worker = new Worker("/runtime/engine.js", { type: "module" });
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await new Promise<T>((resolve, reject) => {
      timer = setTimeout(() => reject(Error("Local check timed out.")), 20000);
      worker.onerror = () => reject(Error("Could not load the local engine."));
      worker.onmessage = ({ data }) =>
        data.error ? reject(Error(data.error)) : resolve(data);
      startWorker(worker, job);
    });
  } finally {
    clearTimeout(timer);
    worker.terminate();
  }
}

export default function RecoverRows({
  recovery,
  result,
  name,
  source,
}: {
  recovery: Recovery;
  result: Result;
  name: string;
  source: string;
}) {
  const [open, toggle] = useState(false);
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");
  const [target, load] = useState<{ image: ArrayBuffer; branches: string[] }>();
  const [selected, choose] = useState<number[]>([]);
  const [candidate, stage] = useState<Candidate>();
  const [branch, pick] = useState("main");
  const [fork, create] = useState(true);
  const [newName, rename] = useState("");
  const [table, setTable] = useState("");
  const [saved, done] = useState("");
  const columns = result.columns.map((c) => c.name);
  const cells = selected.length * columns.length;
  async function perform(fn: () => Promise<void>) {
    lock(true);
    fail("");
    try {
      await fn();
    } catch (e) {
      fail(
        e instanceof Error && !(e instanceof TypeError)
          ? e.message
          : "Connection lost. Check Projects before retrying.",
      );
    } finally {
      lock(false);
    }
  }
  function begin() {
    toggle(true);
    load(undefined);
    stage(undefined);
    choose([]);
    done("");
    setTable("");
    create(true);
    rename("recovered-" + crypto.randomUUID().slice(0, 6));
    void perform(async () => {
      const image = await recovery.read();
      const { branches } = await inspect<{ branches: string[] }>({ image });
      pick(branches.includes(source) ? source : "main");
      load({ image, branches });
    });
  }
  function check() {
    if (!target) return;
    void perform(async () => {
      const rows = result.rows.filter((_, i) => selected.includes(i));
      const checked = await inspect<Candidate>({
        image: target.image,
        branch,
        recover: { table, columns, rows, fork: fork ? newName : "" },
      });
      if (
        !checked.image ||
        checked.active !== (fork ? newName : branch) ||
        !checked.result
      )
        throw Error("Could not verify the insert. Reload the console.");
      stage(checked);
    });
  }
  const shown = candidate?.result.rows ?? result.rows;
  return (
    <>
      <Button size="sm" variant="outline" className="mb-3" onClick={begin}>
        Recover rows
      </Button>
      <Dialog
        open={open}
        onOpenChange={(v) => {
          if (!busy) {
            toggle(v);
            if (!v) {
              load(undefined);
              stage(undefined);
            }
          }
        }}
      >
        <DialogContent
          className="grid-cols-1 max-h-[90dvh] overflow-auto sm:max-w-2xl"
          showCloseButton={!busy}
        >
          <DialogHeader>
            <DialogTitle>Recover rows</DialogTitle>
            <DialogDescription className="break-all">
              Preview branch {source} → project {name} · revision{" "}
              {recovery.revision}
            </DialogDescription>
          </DialogHeader>
          {error && (
            <p role="alert" className="text-destructive break-all">
              {error}
            </p>
          )}
          {saved ? (
            <p role="status" className="break-all">
              {saved}
            </p>
          ) : (
            target && (
              <>
                {!candidate ? (
                  <>
                    <p className="text-xs text-muted-foreground">
                      Select from the first {shown.length} of {result.total}{" "}
                      rows in query order. Table filters do not apply. Use
                      column aliases to match the destination.
                    </p>
                    <div className="grid gap-3 sm:grid-cols-2">
                      <label className="grid gap-1 min-w-0">
                        Destination branch
                        <select
                          className="w-full min-w-0 rounded-md border p-2"
                          value={branch}
                          disabled={busy}
                          onChange={(e) => pick(e.target.value)}
                        >
                          {target.branches.map((b) => (
                            <option key={b} value={b}>
                              {b}
                            </option>
                          ))}
                        </select>
                      </label>
                      <label className="grid gap-1 min-w-0">
                        Table in public
                        <Input
                          disabled={busy}
                          value={table}
                          onChange={(e) => setTable(e.target.value)}
                          placeholder="orders"
                          autoComplete="off"
                        />
                      </label>
                    </div>
                    <label className="flex items-center gap-2">
                      <input
                        type="checkbox"
                        checked={fork}
                        disabled={busy}
                        onChange={(e) => create(e.target.checked)}
                      />
                      Create a new branch first
                    </label>
                    {fork && (
                      <label>
                        New branch name
                        <Input
                          value={newName}
                          disabled={busy}
                          onChange={(e) => rename(e.target.value)}
                          maxLength={64}
                        />
                      </label>
                    )}
                  </>
                ) : (
                  <>
                    <p className="break-all">
                      Checked locally · {shown.length} rows into{" "}
                      <strong>
                        {name} / {candidate.active} / public.{table}
                      </strong>
                      {fork ? " (new branch)" : " (existing branch)"}
                    </p>
                    <details>
                      <summary className="cursor-pointer">
                        Insert statement
                      </summary>
                      <code className="block break-all">{candidate.sql}</code>
                    </details>
                  </>
                )}
                <div className="min-w-0 max-h-60 overflow-auto rounded-md border">
                  <table className="text-xs w-full text-left">
                    <thead className="sticky top-0 bg-muted">
                      <tr>
                        {!candidate && <th className="p-2">Pick</th>}
                        {columns.map((c, i) => (
                          <th key={i} className="p-2">
                            {c}
                          </th>
                        ))}
                      </tr>
                    </thead>
                    <tbody>
                      {shown.map((row, i) => (
                        <tr key={i} className="border-t">
                          {!candidate && (
                            <td className="p-2">
                              <input
                                aria-label={"Recover row " + (i + 1)}
                                type="checkbox"
                                disabled={busy}
                                checked={selected.includes(i)}
                                onChange={(e) =>
                                  choose(
                                    e.target.checked
                                      ? [...selected, i]
                                      : selected.filter((n) => n !== i),
                                  )
                                }
                              />
                            </td>
                          )}
                          {row.map((cell, j) => (
                            <td
                              className="p-2 min-w-20 max-w-64 whitespace-pre-wrap break-all"
                              key={j}
                            >
                              {cell === null ? (
                                <i>NULL</i>
                              ) : cell === "" ? (
                                <i>Empty string</i>
                              ) : (
                                cell
                              )}
                            </td>
                          ))}
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
                {candidate ? (
                  <>
                    <p className="text-xs">
                      Saving uploads the checked project file and may expire the
                      oldest save. Defaults and triggers can affect other data.
                      Tables without unique constraints can accept duplicates.
                    </p>
                    <div className="flex flex-wrap gap-2">
                      <Button
                        variant="outline"
                        disabled={busy}
                        onClick={() => {
                          stage(undefined);
                          fail("");
                        }}
                      >
                        Back
                      </Button>
                      <Button
                        disabled={busy}
                        onClick={() =>
                          void perform(async () => {
                            const revision = await recovery.save(
                              candidate.image,
                            );
                            done(
                              "Saved " +
                                shown.length +
                                " rows to " +
                                name +
                                " / " +
                                candidate.active +
                                " / public." +
                                table +
                                " at revision " +
                                revision +
                                ". You are still in the preview.",
                            );
                          })
                        }
                      >
                        Save to project
                      </Button>
                    </div>
                  </>
                ) : (
                  <>
                    <small>
                      {selected.length} selected · {cells} of 128 cells
                    </small>
                    <Button
                      disabled={
                        busy ||
                        !cells ||
                        cells > 128 ||
                        !table ||
                        (fork && !newName)
                      }
                      onClick={check}
                    >
                      Check insert locally
                    </Button>
                  </>
                )}
              </>
            )
          )}
          {busy && (
            <p role="status">
              {candidate
                ? "Saving project…"
                : target
                  ? "Checking insert…"
                  : "Opening current project…"}
            </p>
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}
