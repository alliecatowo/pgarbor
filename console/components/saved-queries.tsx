// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Bookmark, Download, Plus, Trash2 } from "lucide-react";
import type { Entry } from "@/lib/query-archive";
import { QueryArchive } from "./query-archive";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

type Query = {
  id: string;
  version: number;
  title: string;
  statement: string;
  updated: number;
};

export function DownloadSql({
  text,
  saved = false,
}: {
  text: string;
  saved?: boolean;
}) {
  return (
    <Button
      size="sm"
      variant="outline"
      disabled={!text.trim()}
      onClick={() => {
        const link = document.createElement("a");
        link.href = URL.createObjectURL(
          new Blob([text], { type: "text/plain;charset=utf-8" }),
        );
        link.download = "pgarbor-query.sql";
        link.click();
        setTimeout(() => URL.revokeObjectURL(link.href), 30000);
      }}
    >
      <Download />
      {saved ? "Download saved SQL" : "Download SQL"}
    </Button>
  );
}

export function SavedQueries({
  owner,
  revision,
  branch,
  text,
  disabled,
  load,
}: {
  owner: string;
  revision: number;
  branch: string;
  text: string;
  disabled: boolean;
  load: (value: string) => void;
}) {
  const [open, toggle] = useState(false);
  const [busy, lock] = useState(false);
  const [queries, set] = useState<Query[]>();
  const [title, name] = useState("");
  const [selected, select] = useState<Query>();
  const [error, fail] = useState("");
  const [message, report] = useState("");
  const [archive, showArchive] = useState(false);
  const [filter, search] = useState("");
  function choose(item?: Query) {
    select(item);
    name(item?.title ?? "");
    report("");
  }
  const headers = {
    "content-type": "application/json",
    "x-workspace-owner": owner,
    "x-revision": String(revision),
  };
  const url = "/api/free/saved-queries";
  async function read(): Promise<Query[]> {
    const res = await fetch(url, { headers, cache: "no-store" });
    if (!res.ok)
      throw Error(
        res.status === 409
          ? "Project changed. Download your draft and reopen Cloud SQL."
          : "Could not load saved queries. Retry or sign in again.",
      );
    return (await res.json()).queries;
  }
  async function refresh(
    action?: "create" | "update" | "delete" | "restore",
    entries?: Entry[],
  ) {
    if (busy) return false;
    lock(true);
    fail("");
    report("");
    let committed = false;
    try {
      if (action) {
        const result = await fetch(url, {
          method: "POST",
          headers,
          body: JSON.stringify(
            action === "restore"
              ? { action, queries: entries }
              : {
                  action,
                  id: selected?.id,
                  version: selected?.version,
                  ...(action === "delete" ? {} : { title, statement: text }),
                },
          ),
        });
        if (!result.ok)
          throw Error(
            result.status === 409
              ? "Name taken, library full or another tab made changes. Refresh the list before retrying."
              : result.status === 400 || result.status === 413
                ? "Check the title and SQL length."
                : "Could not confirm the change. Refresh before retrying.",
          );
        committed = true;
        report(
          action === "restore"
            ? "Added saved queries. No SQL was run."
            : action === "delete"
              ? "Deleted saved query."
              : "Query saved. The database is unchanged.",
        );
      }
      set(await read());
      search("");
      select(undefined);
      name("");
    } catch (e) {
      fail(
        e instanceof Error && !(e instanceof TypeError)
          ? e.message
          : "Connection lost. Refresh to check the library.",
      );
    } finally {
      lock(false);
    }
    return committed;
  }
  const valid = title.trim() && text.trim() && text.length <= 8192;
  const visible = queries?.filter((q) =>
    q.title.toLowerCase().includes(filter.trim().toLowerCase()),
  );
  return (
    <>
      <Button
        size="sm"
        variant="outline"
        disabled={disabled}
        onClick={() => {
          choose();
          showArchive(false);
          set(undefined);
          toggle(true);
          void refresh();
        }}
      >
        <Bookmark />
        Saved queries
      </Button>
      <Dialog
        open={open}
        onOpenChange={(value) => {
          if (!busy) toggle(value);
        }}
      >
        <DialogContent
          className="grid-cols-1 max-h-[90dvh] overflow-auto sm:max-w-2xl"
          showCloseButton={!busy}
        >
          <DialogHeader>
            <DialogTitle>Saved queries</DialogTitle>
            <DialogDescription>
              Private to this project’s owner across branches. Saving stores the
              full editor text in the cloud. Keep secrets out. Deleting the
              project deletes these queries.
            </DialogDescription>
          </DialogHeader>
          {busy && <p role="status">Updating library…</p>}
          {error && (
            <p role="alert" className="text-rose-800">
              {error}
            </p>
          )}
          {message && (
            <p role="status" className="text-emerald-800">
              {message}
            </p>
          )}
          <div className="flex flex-wrap items-center gap-2">
            <span className="mr-auto">{queries?.length ?? "—"} of 20</span>
            <Button
              size="sm"
              variant="ghost"
              disabled={busy}
              onClick={() => void refresh()}
            >
              Refresh list
            </Button>
            {selected && (
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() => choose()}
              >
                <Plus />
                New query
              </Button>
            )}
          </div>
          {queries && (
            <div className="grid min-w-0 gap-2">
              <Button
                size="sm"
                variant="outline"
                aria-expanded={archive}
                disabled={busy}
                onClick={() => showArchive(!archive)}
              >
                {archive
                  ? "Close library backup"
                  : "Back up or restore queries"}
              </Button>
              {archive && (
                <QueryArchive
                  queries={queries}
                  busy={busy}
                  read={read}
                  restore={(entries) => refresh("restore", entries)}
                />
              )}
            </div>
          )}
          {queries && !archive && (
            <div className="min-w-0 grid grid-cols-1 gap-4 sm:grid-cols-[11rem_minmax(0,1fr)]">
              <div className="grid gap-2 content-start">
                <Input
                  placeholder="Search by title"
                  aria-label="Search saved queries"
                  value={filter}
                  onChange={(e) => search(e.target.value)}
                />
                <div className="grid grid-cols-1 gap-1 max-h-32 sm:max-h-72 overflow-auto">
                  {visible?.map((q) => (
                    <button
                      type="button"
                      key={q.id}
                      disabled={busy}
                      className="rounded border text-left p-2 break-all hover:bg-muted aria-pressed:border-emerald-600 aria-pressed:bg-emerald-50"
                      aria-pressed={q.id === selected?.id}
                      onClick={() => choose(q)}
                    >
                      {q.title}
                    </button>
                  ))}
                  {!visible?.length && (
                    <small>
                      {queries.length
                        ? "No matching queries."
                        : "Save a draft to reuse it here."}
                    </small>
                  )}
                </div>
              </div>
              <div className="grid min-w-0 grid-cols-1 gap-3 content-start">
                {selected && (
                  <>
                    <strong className="break-all">{selected.title}</strong>
                    <small>
                      Saved {new Date(selected.updated * 1000).toLocaleString()}
                    </small>
                    <pre className="max-h-44 overflow-auto rounded bg-slate-950 text-white text-xs p-3">
                      {selected.statement}
                    </pre>
                    <p className="break-all">
                      Load into the editor on <b>{branch}</b>. Nothing runs
                      until you choose Run.
                    </p>
                    <div className="flex flex-wrap gap-2">
                      <Button
                        size="sm"
                        disabled={busy}
                        onClick={() => {
                          if (
                            text.trim() &&
                            text !== selected.statement &&
                            !confirm(
                              "Replace the entire editor draft? Unsaved text will be lost.",
                            )
                          )
                            return;
                          load(selected.statement);
                          toggle(false);
                        }}
                      >
                        Load query
                      </Button>
                      <DownloadSql saved text={selected.statement} />
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        onClick={() => {
                          if (
                            confirm(
                              "Delete “" +
                                selected.title +
                                "” from this project?",
                            )
                          )
                            void refresh("delete");
                        }}
                      >
                        <Trash2 />
                        Delete query
                      </Button>
                    </div>
                  </>
                )}
                <strong>
                  {selected
                    ? "Replace with current draft"
                    : "Save current draft"}
                </strong>
                <pre className="max-h-28 overflow-auto rounded bg-muted text-xs p-3">
                  {text || "Empty editor"}
                </pre>
                <label>
                  Query title
                  <Input
                    disabled={busy}
                    value={title}
                    maxLength={64}
                    onChange={(e) => name(e.target.value)}
                    placeholder="Weekly ticket sales"
                  />
                </label>
                <small>
                  {text.length.toLocaleString()} / 8,192 characters · No SQL
                  requests used
                </small>
                <Button
                  size="sm"
                  variant={selected ? "outline" : "default"}
                  disabled={
                    busy || !valid || (!selected && queries.length >= 20)
                  }
                  onClick={() => {
                    if (
                      selected &&
                      !confirm(
                        "Overwrite “" +
                          selected.title +
                          "” with the entire current editor draft?",
                      )
                    )
                      return;
                    void refresh(selected ? "update" : "create");
                  }}
                >
                  {selected ? "Replace saved query" : "Save query"}
                </Button>
              </div>
            </div>
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}
