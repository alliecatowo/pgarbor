// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import type { Starter } from "@/lib/starters";
import { useState, useMemo } from "react";
import { ArrowLeft, Cloud, GitBranch, Plus, Play, Save } from "lucide-react";
import dynamic from "next/dynamic";
import { BranchProtection, type Protection } from "./branch-protection";
import { PreviewPlan } from "./preview-plan";
import { ReviewDecision, type Review } from "./preview-reviews";
import { previewOrigin, previewLabel, type Preview } from "./cloud-previews";
import CloudCatalog, { completions, type Catalog } from "./cloud-catalog";
import { DownloadSql, SavedQueries } from "./saved-queries";
import QuerySdk from "./query-sdk";
import QueryTabs, { useQueryTabs } from "./query-tabs";
import { BranchMap } from "./branch-map";
import CloudCompare from "./cloud-compare";
import CloudActivity from "./cloud-activity";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
import Snapshots, { type Branch } from "./snapshots";
import ResultView, { type Result } from "./result-view";
import type { Recovery } from "./recover-rows";
const RecoverRows = dynamic(() => import("./recover-rows"));
const noSchema: Record<string, string[]> = {};
const Editor = dynamic(() => import("./editor"), { ssr: false });
type State = {
  protections?: Protection[];
  catalog?: Catalog;
  revision: number;
  remaining: number;
  branches: string[];
  directory: Branch[];
};
type Change =
  | { kind: "fork" | "snapshot"; name: string }
  | { kind: "restore"; name: string; label: string }
  | { kind: "rewind"; label: string; sequence: string };
export async function execute(
  owner: string,
  revision: number,
  branch = "main",
  sql = "",
  save = false,
  change?: Change,
  editor?: string,
  preview?: string,
  review?: string,
  params?: (string | null)[],
) {
  const response = await fetch(
    review
      ? "/api/free/reviews/query"
      : preview
        ? "/api/free/previews/query"
        : editor
          ? "/api/free/teams/query"
          : "/api/free/workspace/query",
    {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-workspace-owner": owner,
        "x-revision": String(revision),
      },
      body: JSON.stringify({
        branch,
        sql,
        save,
        change,
        editor,
        preview,
        review,
        params,
      }),
    },
  );
  if (review && [403, 409].includes(response.status))
    throw Error(
      "This review ended or the preview changed. Copy your SQL and refresh teams.",
    );
  if (preview && response.status === 409)
    throw Error(
      "Preview changed or expired. Copy your SQL and reopen Database previews.",
    );
  if (editor && response.status === 423)
    throw Error(
      "Only the owner can save to this branch. Load schema to refresh protection or create a new branch.",
    );
  if (editor && response.status === 403)
    throw Error("Editing access ended. Copy your SQL before leaving.");
  if (editor && response.status === 409)
    throw Error(
      "This shared project changed or access ended. Copy your SQL and reopen it from Organizations & teams.",
    );
  if (response.status === 409)
    throw Error(
      "This project changed. Copy your SQL and reopen Cloud SQL from Projects.",
    );
  if (response.status === 429)
    throw Error(
      "Request limit reached. Wait a minute or use the browser editor. Daily queries reset at midnight UTC.",
    );
  if (response.status === 400 && change)
    throw Error("Check the branch or snapshot name and try again.");
  if (response.status === 400 || response.status === 413)
    throw Error("Check your SQL length. The limit is 8,192 characters.");
  if (!response.ok && response.status !== 422)
    throw Error(
      "Could not confirm execution. Check your project before retrying.",
    );
  return {
    ...(await response.json()),
    requestId: response.headers.get("x-pgarbor-request-id") ?? "",
  } as State & {
    requestId: string;
    backup?: string;
    error?: string;
    results?: Result[];
  };
}
export default function CloudSql({
  owner,
  name,
  initial,
  initialBranch = "main",
  template,
  shared,
  preview,
  recovery,
}: {
  recovery?: Recovery;
  preview?: Preview;
  shared?: {
    review?: Review;
    id: string;
    owner: string;
    team: string;
    expires: number;
  };
  owner: string;
  name: string;
  initial: State;
  initialBranch?: string;
  template?: Starter;
}) {
  const review = shared?.review;
  const [state, setState] = useState(initial);
  const workspace = useQueryTabs(initialBranch, template);
  const { current, update, invalidateOthers } = workspace;
  const { branch, text, sample, status, results, index, error } = current;
  const protectedBranch =
    state.protections?.some((r) => r.branch === branch) ?? false;
  const locked = !!shared && protectedBranch;
  const catalog = state.catalog?.branch === branch ? state.catalog : undefined;
  const schema = useMemo(() => completions(catalog), [catalog]);
  const [mapVisible, showMap] = useState(false);
  function switchBranch(name: string) {
    update({
      branch: name,
      results: [],
      requestId: "",
      status: "",
      error: "",
      sample: "",
      index: 0,
    });
    showMap(false);
  }
  const [creating, open] = useState(false);
  const [candidate, rename] = useState("");
  const duplicate = state.branches.includes(candidate);
  const [busy, lock] = useState(false);
  const result = results[index];
  async function run(
    sql: string,
    save = false,
    change?: Change,
    source = branch,
    action?: "catalog" | "sample",
  ) {
    if (busy || (review && save) || (!change && !sql.trim() && !action)) return;
    if (
      preview &&
      change &&
      !confirm(
        "Changing this preview ends any reviews and clears feedback. Continue?",
      )
    )
      return;
    if (
      save &&
      !change &&
      !confirm(
        "Run the full editor and save changes to " +
          (preview
            ? previewLabel(preview) + " / "
            : shared
              ? shared.owner + " / " + name + " / "
              : "") +
          branch +
          (preview
            ? "? This ends any reviews and clears feedback. Preview saves have no undo."
            : "? This may expire the oldest previous save."),
      )
    )
      return;
    lock(true);
    update({
      error: "",
      status: "",
      ...(action === "catalog"
        ? {}
        : { results: [], sample: sql, index: 0, requestId: "" }),
    });
    const start = performance.now();
    try {
      const data = await execute(
        owner,
        state.revision,
        source,
        sql,
        save,
        change,
        review ? undefined : shared?.id,
        preview?.id,
        review?.id,
      );
      if (data.revision !== undefined && data.revision !== state.revision)
        invalidateOthers();
      setState({
        ...state,
        remaining: data.remaining,
        protections: data.protections ?? state.protections,
        catalog:
          data.catalog ??
          (data.revision !== undefined && data.revision !== state.revision
            ? undefined
            : state.catalog),
        directory: data.directory ?? state.directory,
        branches: data.branches ?? state.branches,
        revision: data.revision ?? state.revision,
      });
      if (!change && action !== "catalog")
        update({ requestId: data.requestId });
      if (data.error) throw Error(data.error);
      if (action === "catalog") {
        if (data.catalog?.branch !== branch)
          throw Error(
            "Schema unavailable. Query information_schema.columns for this branch.",
          );
        update({ status: "Loaded schema for " + branch });
        return;
      }
      if (change) {
        if (change.kind === "rewind") {
          update({
            status:
              "Rewound " +
              source +
              " to " +
              change.label +
              ". Previous state saved on " +
              data.backup +
              ".",
          });
        } else if (change.kind === "snapshot")
          update({ status: "Saved " + change.name + " on " + source });
        else {
          update({
            branch: change.name,
            status:
              "Created " +
              change.name +
              " from " +
              source +
              (change.kind === "restore" ? " at " + change.label : ""),
          });
        }
        return;
      }
      const rows = data.results ?? [];
      update({
        results: rows,
        index: Math.max(0, rows.length - 1),
        status:
          (save ? "Saved to " + branch : "Run only") +
          " · " +
          Math.round(performance.now() - start) +
          " ms",
      });
    } catch (e) {
      update({
        error:
          e instanceof Error && !(e instanceof TypeError)
            ? e.message
            : "Connection lost. Check your project before retrying.",
      });
    } finally {
      lock(false);
    }
  }
  return (
    <main className="min-h-dvh bg-slate-50 p-3 sm:p-8">
      <section className="mx-auto max-w-5xl grid grid-cols-1 gap-4">
        <header className="flex min-w-0 flex-wrap items-center gap-3">
          <Button
            variant="outline"
            disabled={busy}
            onClick={() =>
              location.assign(
                preview ? "/console?preview=" + preview.id : "/console",
              )
            }
          >
            <ArrowLeft />
            Projects
          </Button>
          <strong className="break-all">{name}</strong>
          <label className="flex min-w-0 items-center gap-2">
            <GitBranch size={16} />
            <select
              aria-label="Cloud branch"
              className="min-w-0 max-w-60 truncate"
              disabled={busy}
              value={branch}
              onChange={(e) => switchBranch(e.target.value)}
            >
              {state.directory.map((b) => (
                <option key={b.name} value={b.name}>
                  {b.name}
                  {state.protections?.some((rule) => rule.branch === b.name)
                    ? " · Protected"
                    : ""}
                  {b.from ? " · from " + b.from : ""}
                </option>
              ))}
            </select>
          </label>
          <Button
            variant="outline"
            disabled={busy}
            onClick={() => showMap(true)}
          >
            <GitBranch />
            Branch map
          </Button>
          <Dialog open={mapVisible} onOpenChange={showMap}>
            <DialogContent className="max-h-[85dvh] overflow-y-auto grid-cols-1 sm:max-w-xl">
              <DialogHeader>
                <DialogTitle>Branch map</DialogTitle>
                <DialogDescription>
                  Switch the current tab while keeping its SQL draft. Results
                  clear when you switch.
                </DialogDescription>
              </DialogHeader>
              <BranchMap
                branches={state.directory}
                active={branch}
                disabled={busy}
                choose={switchBranch}
                protectedNames={state.protections?.map((r) => r.branch)}
              />
            </DialogContent>
          </Dialog>
          {!preview && !shared && state.protections && (
            <BranchProtection
              owner={owner}
              branch={branch}
              revision={state.revision}
              branches={state.branches}
              rules={state.protections}
              busy={busy}
              update={(protections) =>
                setState((current) => ({ ...current, protections }))
              }
            />
          )}
          {state.directory.length > 1 && (
            <CloudCompare
              key={branch + ":" + state.revision}
              active={branch}
              branches={state.directory}
              draft={text}
              disabled={busy}
              query={async (source, sql) => {
                const data = await execute(
                  owner,
                  state.revision,
                  source,
                  sql,
                  false,
                  undefined,
                  review ? undefined : shared?.id,
                  preview?.id,
                  review?.id,
                );
                if (Number.isSafeInteger(data.remaining))
                  setState((prev) => ({ ...prev, remaining: data.remaining }));
                if (data.error) throw Error(data.error);
                if (data.revision !== state.revision)
                  throw Error("Save changed. Reopen Cloud SQL.");
                return data;
              }}
            />
          )}
          {preview && !shared && (
            <PreviewPlan
              key={preview.id + ":" + branch + ":" + state.revision}
              owner={owner}
              preview={preview.id}
              label={previewLabel(preview)}
              branch={branch}
              revision={state.revision}
              disabled={busy}
              onBudget={(remaining) =>
                setState((prev) => ({ ...prev, remaining }))
              }
              onSaved={(revision) => {
                setState((prev) => ({ ...prev, revision, catalog: undefined }));
                invalidateOthers();
                update({
                  results: [],
                  requestId: "",
                  sample: "",
                  error: "",
                  status:
                    "Saved tested migrations on " +
                    branch +
                    " · revision " +
                    revision,
                });
              }}
            />
          )}
          {!review && (
            <>
              <Button
                variant="outline"
                disabled={busy}
                onClick={() => {
                  rename("");
                  open(true);
                }}
              >
                <Plus />
                New branch
              </Button>
              <Dialog open={creating} onOpenChange={open}>
                <DialogContent>
                  <DialogHeader>
                    <DialogTitle>New branch</DialogTitle>
                    <DialogDescription className="break-all">
                      Start from the last saved state of {branch}. This uses one
                      request{preview ? "" : " and may expire the oldest save"}.
                      Editor text carries over without running.
                    </DialogDescription>
                  </DialogHeader>
                  <form
                    className="grid gap-3"
                    onSubmit={(e) => {
                      e.preventDefault();
                      if (busy || duplicate) return;
                      open(false);
                      void run("", true, { kind: "fork", name: candidate });
                    }}
                  >
                    <label className="grid gap-2">
                      Branch name
                      <Input
                        required
                        value={candidate}
                        onChange={(e) => rename(e.target.value)}
                        placeholder="ticket-pricing"
                        maxLength={64}
                        pattern="[a-zA-Z0-9_][a-zA-Z0-9_.\-]{0,63}"
                        title="Start with a letter, digit or underscore. Dots and dashes are also allowed after that."
                      />
                    </label>
                    {duplicate && (
                      <p role="alert" className="text-destructive">
                        That branch already exists.
                      </p>
                    )}
                    <Button
                      type="submit"
                      disabled={busy || duplicate || !candidate}
                    >
                      Create branch
                    </Button>
                  </form>
                </DialogContent>
              </Dialog>
            </>
          )}
          {!shared && !preview && (
            <CloudActivity
              lastRun={current.requestId}
              revision={state.revision}
              owner={owner}
              disabled={busy}
            />
          )}
          <small className="sm:ml-auto">
            {state.remaining} requests left today · UTC
          </small>
        </header>
        {preview && (
          <div className="rounded-lg border border-emerald-300 bg-emerald-50 p-3 text-sm break-all">
            <b>Private preview · {previewLabel(preview)}</b> ·{" "}
            {previewOrigin(preview)}. SQL saves stay in this copy until{" "}
            {new Date(preview.expires * 1000).toLocaleString()}. Download it
            from Database previews before expiry.
          </div>
        )}
        {review && shared && (
          <div className="rounded-lg border border-indigo-300 bg-indigo-50 p-3 text-sm break-all">
            <b>Preview review · {shared.team}</b> · {shared.owner} shared
            revision {review.revision} until{" "}
            {new Date(shared.expires * 1000).toLocaleString()}. All writes are
            discarded.
          </div>
        )}
        {protectedBranch && (
          <div className="rounded-lg border border-sky-200 bg-sky-50 p-3 text-sm break-all">
            <strong>Owner-only saves · {branch}</strong>{" "}
            {locked
              ? "Run discards writes. Create a new branch to save changes."
              : "You can save here. Apps and team editors cannot."}
          </div>
        )}
        {shared && !review && (
          <div className="rounded-lg border border-amber-300 bg-amber-50 p-3 text-sm break-all">
            <b>Team editor · {shared.team}</b> · {shared.owner} owns this
            project. Saving changes their database. Access ends{" "}
            {new Date(shared.expires * 1000).toLocaleString()}.
          </div>
        )}
        <div className="grid min-w-0 grid-cols-1 gap-4 lg:grid-cols-[16rem_minmax(0,1fr)]">
          <CloudCatalog
            key={branch + ":" + state.revision}
            catalog={catalog}
            branch={branch}
            busy={busy}
            load={() => void run("", false, undefined, branch, "catalog")}
            preview={(query) =>
              void run(query, false, undefined, branch, "sample")
            }
          />
          <div className="grid min-w-0 content-start gap-4">
            <div className="min-w-0 overflow-hidden rounded-xl border bg-white shadow-sm">
              <div className="p-4 border-b">
                <h1 className="flex gap-2 items-center text-lg font-semibold">
                  <Cloud />
                  Cloud SQL
                </h1>
                <p className="text-sm text-muted-foreground">
                  {review
                    ? "Test SQL against this revision. Each run starts from a fresh copy."
                    : "Each run starts from the saved branch. Run discards writes. Run & save applies the full editor in one update."}
                </p>
              </div>
              {template && workspace.showGuide && (
                <p className="px-4 pb-3 text-sm text-emerald-800">
                  {template.question} Run Query 1 for the baseline, then Query 2
                  to try “{template.action}” on preview. Query 3 reads main.
                </p>
              )}
              <QueryTabs
                workspace={workspace}
                busy={busy}
                branches={state.branches}
                name={name}
              />
              <div className="flex flex-wrap gap-2 px-4 pt-3">
                {!shared && !preview && (
                  <SavedQueries
                    owner={owner}
                    revision={state.revision}
                    branch={branch}
                    text={text}
                    disabled={busy}
                    load={(sql) => {
                      update({
                        text: sql,
                        results: [],
                        requestId: "",
                        index: 0,
                        error: "",
                        sample: "",
                        status: "Query loaded. Review before running.",
                      });
                    }}
                  />
                )}
                {!shared && (
                  <QuerySdk
                    key={current.id}
                    sql={text}
                    branch={branch}
                    owner={owner}
                    preview={preview?.id}
                    disabled={busy}
                    test={async (params) => {
                      const data = await execute(
                        owner,
                        state.revision,
                        branch,
                        text,
                        false,
                        undefined,
                        undefined,
                        preview?.id,
                        undefined,
                        params,
                      );
                      if (data.remaining !== undefined)
                        setState((prev) => ({
                          ...prev,
                          remaining: data.remaining,
                        }));
                      return data;
                    }}
                  />
                )}
                <DownloadSql text={text} />
              </div>
              {workspace.tabs.map((tab) => (
                <div key={tab.id} hidden={tab.id !== current.id}>
                  <Editor
                    value={tab.text}
                    onRun={(sql) => {
                      if (tab.id === current.id) void run(sql);
                    }}
                    onChange={(text) => {
                      if (tab.id === current.id) update({ text });
                    }}
                    schema={tab.id === current.id ? schema : noSchema}
                  />
                </div>
              ))}
              <div className="flex flex-wrap gap-2 items-center border-t p-3">
                <span
                  className="mr-auto min-w-0 basis-full sm:basis-auto text-sm wrap-anywhere empty:hidden"
                  role="status"
                >
                  {busy ? "Running on PGArbor…" : status}
                </span>
                <Button
                  variant="outline"
                  disabled={busy || !text.trim()}
                  onClick={() => void run(text)}
                >
                  <Play />
                  Run
                </Button>
                {!review && (
                  <Button
                    disabled={busy || locked || !text.trim()}
                    onClick={() => void run(text, true)}
                  >
                    <Save />
                    Run &amp; save
                  </Button>
                )}
              </div>
            </div>
            <div className="min-w-0 rounded-xl border bg-white overflow-auto p-4 shadow-sm">
              {error ? (
                <p role="alert" className="break-words text-red-700">
                  {error}
                </p>
              ) : result ? (
                <>
                  {sample && sample !== text && (
                    <code className="mb-2 block break-all text-xs">
                      Last run · {sample}
                    </code>
                  )}
                  <div className="flex flex-wrap gap-2 items-center pb-3">
                    {results.map((entry, i) => (
                      <Button
                        key={i}
                        size="sm"
                        variant={i === index ? "secondary" : "ghost"}
                        onClick={() => update({ index: i })}
                      >
                        {i + 1} · {entry.tag}
                      </Button>
                    ))}
                    <small>
                      {result.rows.length} of {result.total} rows
                    </small>
                  </div>
                  {recovery &&
                    preview &&
                    !shared &&
                    result.rows.length > 0 &&
                    result.columns.length > 0 && (
                      <RecoverRows
                        key={current.id + "-recover-" + index}
                        name={name}
                        recovery={recovery}
                        result={result}
                        source={branch}
                      />
                    )}
                  {result.columns.length > 0 && (
                    <ResultView
                      key={current.id + "-result-" + index}
                      result={result}
                    />
                  )}
                </>
              ) : (
                <p className="text-sm text-muted-foreground">
                  Results appear here. Use ⌘ or Ctrl + Enter to run selected SQL
                  without saving.
                </p>
              )}
            </div>
          </div>
        </div>
        {review ? (
          <ReviewDecision owner={owner} review={review} />
        ) : (
          <div className="min-w-0">
            <Snapshots
              project={
                shared || preview
                  ? undefined
                  : { owner, revision: state.revision }
              }
              rewind={
                shared || preview
                  ? undefined
                  : (label, sequence) =>
                      void run("", true, { kind: "rewind", label, sequence })
              }
              preventSnapshot={locked}
              cloud
              branches={state.directory}
              active={branch}
              disabled={busy}
              inTransaction={false}
              save={(name) => void run("", true, { kind: "snapshot", name })}
              restore={({ branch: source, label }, name) =>
                void run("", true, { kind: "restore", name, label }, source)
              }
            />
          </div>
        )}
      </section>
    </main>
  );
}
