// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import {
  GitPullRequest,
  Copy,
  Plus,
  GitBranch,
  Database,
  Terminal,
  RefreshCw,
} from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
import { Button } from "./ui/button";
import { RepositoryFields, WorkflowSetup } from "./repository-setup";
import { Input } from "./ui/input";

type Connection = {
  id: string;
  repository: string;
  repository_id: string;
  repository_owner_id: string;
  expires: number;
  previews: number;
  queries: number;
  preview_checks: number;
};
export function GithubAccess({
  owner,
  revision,
  disabled,
}: {
  owner: string;
  revision: number;
  disabled: boolean;
}) {
  const [connections, set] = useState<Connection[]>();
  const [adding, add] = useState(false);
  const [previews, allowPreviews] = useState(true);
  const [checks, allowChecks] = useState(false);
  const [queries, allowQueries] = useState(false);
  const [busy, lock] = useState(false);
  const [open, toggle] = useState(false);
  const [error, fail] = useState("");
  const [copied, mark] = useState("");
  async function copy(key: string, value: string) {
    try {
      await navigator.clipboard.writeText(value);
      mark(key);
    } catch {
      fail("Select the value to copy it manually.");
    }
  }
  function reset() {
    add(false);
    allowQueries(false);
    allowChecks(false);
    allowPreviews(true);
  }
  const headers = {
    "content-type": "application/json",
    "x-workspace-owner": owner,
    "x-revision": String(revision),
  };
  async function sync(method = "GET", body?: object) {
    lock(true);
    fail("");
    mark("");
    try {
      const url = "/api/free/github";
      if (method !== "GET") {
        const res = await fetch(url, {
          method,
          headers,
          body: JSON.stringify(body),
        });
        if (!res.ok)
          throw Error(
            res.status === 429
              ? "Wait a minute before trying again."
              : res.status === 403
                ? "Check your password and sign in again."
                : res.status === 409
                  ? "Already connected, at the limit, or the save changed. Refresh Projects before retrying."
                  : "Check the repository details or refresh Projects.",
          );
      }
      const res = await fetch(url, { headers, cache: "no-store" });
      if (!res.ok) throw Error("Refresh Projects and sign in again.");
      const data = await res.json();
      set(data.connections ?? (data.connection ? [data.connection] : []));
      reset();
    } catch (e) {
      fail(e instanceof Error ? e.message : "Could not update GitHub access.");
    } finally {
      lock(false);
    }
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled || busy}
        onClick={() => {
          reset();
          toggle(true);
          set(undefined);
          void sync();
        }}
      >
        <GitPullRequest />
        GitHub Actions
      </Button>
      <Dialog open={open} onOpenChange={toggle}>
        <DialogContent className="max-h-[90dvh] overflow-auto grid-cols-1 sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>GitHub Actions</DialogTitle>
            <DialogDescription>
              Connect up to three repositories for 30 days each. They share this
              project’s two preview slots and daily SQL allowance.
            </DialogDescription>
          </DialogHeader>
          {error && (
            <p role="alert" className="text-red-700 text-sm">
              {error}
            </p>
          )}
          {!connections ? (
            <p>
              {busy ? "Loading repositories…" : "Repositories unavailable."}
            </p>
          ) : (
            <>
              {!!connections.length && !adding && (
                <>
                  <div className="flex items-center justify-between">
                    <strong className="text-sm">
                      {connections.length} of 3 connected
                    </strong>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={busy}
                      onClick={() => void sync()}
                    >
                      <RefreshCw />
                      Refresh
                    </Button>
                  </div>
                  {connections.map((c) => {
                    const command =
                      "gh variable set PGARBOR_PREVIEWS --repo='" +
                      c.repository +
                      "' --body='" +
                      c.id +
                      "'";
                    const run = `gh workflow run pgarbor-cloud.yml --repo='${c.repository}' --ref main -f connection='${c.id}' -f revision=${revision}`;
                    return (
                      <section
                        key={c.id}
                        aria-label={c.repository}
                        className="grid grid-cols-1 min-w-0 gap-3 rounded-xl border p-3 text-sm"
                      >
                        <div className="grid gap-1 break-all">
                          <strong>{c.repository}</strong>
                          <small className="text-muted-foreground">
                            Repository {c.repository_id} · Owner{" "}
                            {c.repository_owner_id}
                          </small>
                          <small>
                            Expires{" "}
                            {new Date(c.expires * 1000).toLocaleString()}
                          </small>
                        </div>
                        <div className="flex flex-wrap gap-2">
                          {!!c.previews && (
                            <span className="inline-flex items-center gap-1 rounded bg-emerald-50 px-2 py-1 text-xs font-medium text-emerald-900">
                              <GitBranch size={14} />
                              PR previews
                            </span>
                          )}
                          {!!c.preview_checks && (
                            <span>Preview SQL checks</span>
                          )}
                          {!!c.queries && (
                            <span className="inline-flex items-center gap-1 rounded bg-amber-50 px-2 py-1 text-xs font-medium text-amber-900">
                              <Database size={14} />
                              SQL access
                            </span>
                          )}
                        </div>
                        <label className="grid gap-1">
                          Connection ID
                          <Input
                            className="font-mono text-xs"
                            readOnly
                            value={c.id}
                            onFocus={(e) => e.currentTarget.select()}
                          />
                        </label>
                        <WorkflowSetup access={c} />
                        {!!c.queries && (
                          <details className="rounded-lg bg-muted p-2">
                            <summary className="cursor-pointer font-medium">
                              Check main at revision {revision}
                            </summary>
                            <p className="my-2">
                              Install the current SQL workflow first. This
                              checks the saved project on main and discards
                              writes. If a new save arrives before the run
                              starts, refresh Projects and review the new
                              revision.
                            </p>
                            <code className="block break-all text-xs">
                              {run}
                            </code>
                            <Button
                              type="button"
                              className="mt-2"
                              variant="outline"
                              size="sm"
                              onClick={() => void copy(run, run)}
                            >
                              <Copy />
                              {copied === run ? "Copied" : "Copy SQL check"}
                            </Button>
                          </details>
                        )}
                        {!!c.previews && (
                          <details className="rounded-lg bg-muted p-2">
                            <summary className="cursor-pointer font-medium">
                              Configure PR previews
                            </summary>
                            <p className="mt-2">
                              Install both{" "}
                              <a
                                className="underline"
                                href="/docs/platform/#database-previews"
                                target="_blank"
                                rel="noopener noreferrer"
                              >
                                workflow files
                              </a>
                              . Run this once to set the repository variable. It
                              replaces any existing value.
                            </p>
                            <code className="block break-all select-all text-xs my-2">
                              {command}
                            </code>
                            <Button
                              disabled={busy}
                              variant="outline"
                              size="sm"
                              onClick={() => void copy("setup" + c.id, command)}
                            >
                              <Terminal />
                              {copied === "setup" + c.id
                                ? "Copied"
                                : "Copy command"}
                            </Button>
                          </details>
                        )}
                        <div className="flex flex-wrap justify-between gap-2">
                          <Button
                            disabled={busy}
                            size="sm"
                            variant="outline"
                            onClick={() => void copy(c.id, c.id)}
                          >
                            <Copy />
                            {copied === c.id ? "Copied" : "Copy ID"}
                          </Button>
                          <Button
                            disabled={busy}
                            size="sm"
                            variant="ghost"
                            className="text-destructive"
                            onClick={() => {
                              if (
                                confirm(
                                  "Revoke " +
                                    c.repository +
                                    " and delete its PR previews and reviews?",
                                )
                              )
                                void sync("DELETE", { id: c.id });
                            }}
                          >
                            Revoke access
                          </Button>
                        </div>
                      </section>
                    );
                  })}
                  {connections.length < 3 && (
                    <Button
                      disabled={busy}
                      onClick={() => {
                        fail("");
                        add(true);
                      }}
                    >
                      <Plus />
                      Add repository
                    </Button>
                  )}
                </>
              )}
              {(adding || connections.length === 0) && (
                <form
                  className="grid gap-3"
                  onSubmit={(e) => {
                    e.preventDefault();
                    const data = Object.fromEntries(
                      new FormData(e.currentTarget),
                    );
                    if (!queries && !previews) return;
                    e.currentTarget.querySelector<HTMLInputElement>(
                      "input[type=password]",
                    )!.value = "";
                    void sync("POST", {
                      ...data,
                      queries,
                      previews,
                      preview_checks: previews && checks,
                    });
                  }}
                >
                  <RepositoryFields />
                  <label>
                    Account password
                    <Input
                      name="password"
                      autoComplete="current-password"
                      required
                      type="password"
                    />
                  </label>
                  <fieldset className="grid gap-2 text-sm">
                    <legend className="font-semibold mb-1">
                      Workflow permissions
                    </legend>
                    <label className="flex gap-3 rounded-lg border p-3 has-checked:border-emerald-600">
                      <input
                        type="checkbox"
                        checked={previews}
                        onChange={(e) => {
                          allowPreviews(e.target.checked);
                          if (!e.target.checked) allowChecks(false);
                        }}
                        className="mt-1 self-start"
                      />
                      <span>
                        <b className="block">PR previews</b>Create and retire
                        copies for this repository. The workflow receives a
                        private link and cannot query data.
                      </span>
                    </label>
                    <label className="flex gap-3 rounded-lg border p-3 has-checked:border-amber-600">
                      <input
                        type="checkbox"
                        checked={previews && checks}
                        disabled={!previews}
                        onChange={(e) => allowChecks(e.target.checked)}
                        className="mt-1 self-start"
                      />
                      <span>
                        <b className="block">Preview SQL checks</b>Let trusted
                        jobs on main read this repository’s PR copies. Changes
                        are discarded. Protect the pgarbor-cloud environment.
                      </span>
                    </label>
                    <label className="flex gap-3 rounded-lg border p-3 has-checked:border-amber-600">
                      <input
                        type="checkbox"
                        checked={queries}
                        onChange={(e) => allowQueries(e.target.checked)}
                        className="mt-1 self-start"
                      />
                      <span>
                        <b className="block">SQL access</b>Allow manual checks
                        to read project data from main. Writes are discarded.
                        Protect main and the pgarbor-cloud environment.
                      </span>
                    </label>
                  </fieldset>
                  <Button
                    type="submit"
                    disabled={busy || (!previews && !queries)}
                  >
                    Connect repository
                  </Button>
                  {adding && (
                    <Button
                      variant="ghost"
                      disabled={busy}
                      onClick={() => {
                        reset();
                        fail("");
                      }}
                    >
                      Cancel
                    </Button>
                  )}
                </form>
              )}
            </>
          )}
          <a
            className="underline"
            href="/docs/platform/#connect-github-actions"
            target="_blank"
            rel="noopener noreferrer"
          >
            Find IDs and install the workflow
          </a>
        </DialogContent>
      </Dialog>
    </>
  );
}
