// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import Link from "next/link";
import { useState } from "react";
import { Blocks, RefreshCw, Pause, Play, ShieldAlert } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";

type Token = { id: string; expires: number; last_read: number | null };
type Grant = Token & {
  writable: number;
  branch_name: string | null;
  preview: string | null;
  name: string | null;
  repository: string | null;
  vercel: { team: string; project_id: string; deployment_id?: string } | null;
};
type Inventory = {
  pause: { id: string; started: number } | null;
  apps: Grant[];
  monitoring: Token[];
  repositories: {
    repository: string;
    expires: number;
    queries: number;
    previews: number;
    preview_checks: number;
  }[];
  backup: {
    repository: string;
    expires: number;
    confirmed: number | null;
  } | null;
};
const date = (seconds: number) => new Date(seconds * 1000).toLocaleString();

export function CloudIntegrations({
  owner,
  revision,
  disabled,
  paused,
  onChange,
}: {
  owner: string;
  revision: number;
  disabled: boolean;
  paused: boolean;
  onChange: (paused: boolean) => void;
}) {
  const [open, toggle] = useState(false);
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");
  const [info, set] = useState<Inventory>();
  const [action, choose] = useState(false);
  const headers = {
    "content-type": "application/json",
    "x-workspace-owner": owner,
    "x-revision": String(revision),
  };
  async function sync(change?: {
    path: string;
    method: "POST" | "DELETE";
    data: object;
  }) {
    lock(true);
    fail("");
    choose(false);
    try {
      const url = "/api/free/integrations";
      if (change) {
        const response = await fetch("/api/free/" + change.path, {
          method: change.method,
          headers,
          body: JSON.stringify(change.data),
        });
        if (!response.ok)
          throw Error(
            response.status === 429
              ? "Wait a minute and try again."
              : response.status === 403
                ? "Check your password."
                : "Access changed. Refresh Projects and review the current grants.",
          );
      }
      const result = await fetch(url, { headers, cache: "no-store" });
      if (!result.ok) throw Error("Refresh Projects and sign in again.");
      const current: Inventory = await result.json();
      set(current);
      onChange(!!current.pause);
    } catch (e) {
      set(undefined);
      fail(
        e instanceof Error
          ? e.message
          : "Refresh to verify integration status.",
      );
    } finally {
      lock(false);
    }
  }
  const grants = [...(info?.apps ?? []), ...(info?.monitoring ?? [])];
  const total =
    grants.length + (info?.repositories.length ?? 0) + Number(!!info?.backup);
  return (
    <>
      <Button
        disabled={disabled || busy}
        variant="outline"
        onClick={() => {
          set(undefined);
          toggle(true);
          void sync();
        }}
      >
        {paused ? <ShieldAlert className="text-amber-700" /> : <Blocks />}{" "}
        Integrations{paused ? " paused" : ""}
      </Button>
      <Dialog
        open={open}
        onOpenChange={(value) => {
          if (!busy) {
            toggle(value);
            choose(false);
          }
        }}
      >
        <DialogContent className="max-h-[90dvh] overflow-auto grid-cols-1 sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>Integrations</DialogTitle>
            <DialogDescription>
              Review external access to this project and its previews. Browser
              sessions and team access are managed separately.
            </DialogDescription>
          </DialogHeader>
          <Link
            className="text-xs underline"
            href="/docs/platform/#pause-integrations-during-an-incident"
            target="_blank"
            rel="noopener noreferrer"
          >
            Incident response guide ↗
          </Link>
          <div className="flex items-center justify-between gap-2 text-sm">
            <strong>
              {busy
                ? "Checking access…"
                : info
                  ? total + " configured"
                  : "Status unavailable"}
            </strong>
            <Button
              size="sm"
              variant="outline"
              disabled={busy}
              onClick={() => void sync()}
            >
              <RefreshCw />
              Refresh access
            </Button>
          </div>
          {error && (
            <p role="alert" className="text-sm text-red-700">
              {error}
            </p>
          )}
          {info && (
            <>
              <section
                className={
                  "grid gap-2 rounded-xl border p-3 text-sm " +
                  (info.pause ? "border-amber-300 bg-amber-50" : "bg-muted/50")
                }
              >
                <strong>
                  {info.pause
                    ? "Paused since " + date(info.pause.started)
                    : "External access enabled"}
                </strong>
                <p>
                  {info.pause
                    ? "Review every grant before resuming. All unexpired grants will work again, including any added while paused."
                    : "Pause apps, GitHub jobs, scheduled backups and monitoring without deleting grants or previews. Expiration clocks keep running."}
                </p>
                {!action ? (
                  <Button
                    variant="outline"
                    disabled={busy}
                    onClick={() => choose(true)}
                  >
                    {info.pause ? <Play /> : <Pause />}
                    {info.pause ? "Resume integrations" : "Pause integrations"}
                  </Button>
                ) : (
                  <form
                    className="grid gap-2"
                    onSubmit={(e) => {
                      e.preventDefault();
                      const password = new FormData(e.currentTarget).get(
                        "password",
                      );
                      void sync({
                        path: "integrations",
                        method: "POST",
                        data: {
                          password,
                          action: info.pause ? "resume" : "pause",
                          id: info.pause?.id,
                        },
                      });
                    }}
                  >
                    {!info.pause && (
                      <small>
                        Scrapes will fail. Scheduled backups and PR cleanup can
                        be missed. Already delivered data cannot be recalled.
                      </small>
                    )}
                    <label>
                      Confirm integration password
                      <Input
                        name="password"
                        type="password"
                        autoComplete="current-password"
                        maxLength={128}
                        required
                      />
                    </label>
                    <div className="flex gap-2 flex-wrap">
                      <Button disabled={busy} type="submit">
                        {info.pause ? "Confirm resume" : "Confirm pause"}
                      </Button>
                      <Button
                        disabled={busy}
                        variant="outline"
                        type="button"
                        onClick={() => choose(false)}
                      >
                        Cancel
                      </Button>
                    </div>
                  </form>
                )}
              </section>
              <section className="grid gap-2 text-sm">
                <h3 className="font-semibold">Apps and monitoring</h3>
                {!grants.length && (
                  <p className="text-muted-foreground">No unexpired grants.</p>
                )}
                {grants.map((g) => {
                  const app = "writable" in g ? (g as Grant) : null;
                  const path = app
                    ? app.preview
                      ? "previews/access?id=" + encodeURIComponent(app.preview)
                      : "sql/access"
                    : "metrics/access";
                  const kind = app
                    ? app.vercel
                      ? "Vercel"
                      : "SQL token"
                    : "Monitoring";
                  return (
                    <article
                      key={g.id}
                      className="grid gap-1 rounded-lg border p-3 text-xs break-all"
                    >
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <strong>
                          {kind} · {g.id.slice(0, 8)}
                        </strong>
                        <Button
                          size="sm"
                          variant="outline"
                          disabled={busy || action}
                          aria-label={"Revoke " + kind + " " + g.id.slice(0, 8)}
                          onClick={() => {
                            if (
                              confirm(
                                "Permanently revoke " +
                                  kind +
                                  " " +
                                  g.id.slice(0, 8) +
                                  "? Existing clients will lose access.",
                              )
                            )
                              void sync({
                                method: "DELETE",
                                path,
                                data: { id: g.id },
                              });
                          }}
                        >
                          Revoke
                        </Button>
                      </div>
                      {app && (
                        <p>
                          {app.preview
                            ? [app.repository, app.name]
                                .filter(Boolean)
                                .join(" · ")
                            : "Project"}{" "}
                          ·{" "}
                          {app.branch_name
                            ? "Branch " + app.branch_name
                            : "All branches"}{" "}
                          · {app.writable ? "Read and save" : "Read only"}
                        </p>
                      )}
                      {app?.vercel && (
                        <p>
                          {app.vercel.team} · {app.vercel.project_id} ·{" "}
                          {app.vercel.deployment_id ?? "Production"}
                        </p>
                      )}
                      <p>
                        {g.last_read
                          ? "Last used " + date(g.last_read)
                          : "Never used"}
                      </p>
                      <p>Expires {date(g.expires)}</p>
                    </article>
                  );
                })}
              </section>
              <section className="grid gap-2 text-sm">
                <h3 className="font-semibold">GitHub Actions and backups</h3>
                {!info.repositories.length && !info.backup && (
                  <p className="text-muted-foreground">
                    No unexpired connections.
                  </p>
                )}
                {info.repositories.map((r) => (
                  <article
                    key={r.repository}
                    className="grid gap-1 rounded-lg border p-3 text-xs break-all"
                  >
                    <strong>{r.repository}</strong>
                    <p>
                      {[
                        r.queries ? "SQL" : null,
                        r.previews ? "PR previews" : null,
                        r.preview_checks ? "Preview checks" : null,
                      ]
                        .filter(Boolean)
                        .join(" · ")}
                    </p>
                    <p>Expires {date(r.expires)}</p>
                  </article>
                ))}
                {info.backup && (
                  <article className="grid gap-1 rounded-lg border p-3 text-xs break-all">
                    <strong>{info.backup.repository} · Encrypted backup</strong>
                    <p>
                      {info.backup.confirmed
                        ? "Last confirmed " + date(info.backup.confirmed)
                        : "No confirmed uploads"}
                    </p>
                    <p>Expires {date(info.backup.expires)}</p>
                  </article>
                )}
                {!!info.repositories.length && (
                  <small>
                    Disconnect in GitHub Actions. Disconnecting deletes linked
                    PR previews.
                  </small>
                )}
                {info.backup && (
                  <small>Manage backup access in Back up &amp; verify.</small>
                )}
              </section>
            </>
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}
