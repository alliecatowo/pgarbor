// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { connectionCheck } from "@/lib/connection-check";
import { startWorker } from "@/lib/browser-engine";
import { useState, useEffect, useEffectEvent } from "react";
import Link from "next/link";
import { KeyRound, Radio, Copy, RefreshCw } from "lucide-react";
import { Button } from "./ui/button";
import { WorkflowSetup } from "./repository-setup";
import { Input } from "./ui/input";

type Key = {
  paused_at?: number | null;
  daily_limit?: number | null;
  used_today?: number;
  writable?: number;
  branch_name?: string | null;
  vercel?: {
    team: string;
    team_id: string;
    project_id: string;
    deployment_id?: string;
  };
  id: string;
  expires: number;
  last_read: number | null;
};

const date = (time: number) => new Date(time * 1000).toLocaleString();
export default function TokenAccess({
  owner,
  revision,
  app = false,
  preview,
  initialTokens = 0,
  disabled = false,
}: {
  app?: boolean;
  preview?: string;
  initialTokens?: number;
  disabled?: boolean;
  owner: string;
  revision: number;
}) {
  const path = preview
    ? "/api/free/previews/access?id=" + encodeURIComponent(preview)
    : app
      ? "/api/free/sql/access"
      : "/api/free/metrics/access";
  const [reservation, reserve] = useState<string>();
  const [federated, federate] = useState(false);
  const [branches, setBranches] = useState(["main"]);
  const [open, toggle] = useState(false);
  const [keys, set] = useState<Key[]>();
  const count = keys?.length ?? initialTokens;
  const [issued, show] = useState<{ id: string; token: string }>();
  const [error, fail] = useState("");
  const [busy, lock] = useState(false);
  const [copied, mark] = useState(false);
  // Integrations can change the grant while this inline panel stays open.
  // Fetch authorized data again without discarding a just-issued credential.
  const refreshGrants = useEffectEvent(() => {
    if (open && app && !disabled) void sync();
  });
  useEffect(() => {
    const refresh = () => refreshGrants();
    window.addEventListener("pgarbor:sql-grants-changed", refresh);
    return () =>
      window.removeEventListener("pgarbor:sql-grants-changed", refresh);
  }, []);
  async function loadBranches() {
    if (busy) return;
    lock(true);
    fail("");
    let worker: Worker | undefined;
    try {
      const response = await fetch(
        preview
          ? "/api/free/previews?id=" + encodeURIComponent(preview)
          : "/api/free/workspace",
        {
          cache: "no-store",
          headers: {
            "x-workspace-owner": owner,
            "x-revision": String(revision),
          },
          signal: AbortSignal.timeout(20000),
        },
      );
      if (
        !response.ok ||
        (!preview && Number(response.headers.get("x-revision")) !== revision)
      )
        throw Error();
      const image = await response.arrayBuffer();
      const reader = new Worker("/runtime/engine.js", { type: "module" });
      worker = reader;
      const names = await new Promise<string[]>((resolve, reject) => {
        const timeout = setTimeout(() => reject(Error()), 30000);
        reader.onerror = () => {
          clearTimeout(timeout);
          reject(Error());
        };
        reader.onmessage = ({ data }) => {
          clearTimeout(timeout);
          if (
            data.error ||
            !Array.isArray(data.branches) ||
            !data.branches.includes("main")
          )
            return reject(Error());
          resolve(
            data.branches.filter((value: string) =>
              /^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(value),
            ),
          );
        };
        startWorker(reader, { image }, [image]);
      });
      setBranches(["main", ...names.filter((n) => n !== "main")]);
    } catch {
      fail("Could not load saved branches. Refresh Projects and try again.");
    } finally {
      worker?.terminate();
      lock(false);
    }
  }
  async function sync(method = "GET", body?: object) {
    if (busy) return;
    lock(true);
    fail("");
    mark(false);
    const headers = {
      "x-workspace-owner": owner,
      "x-revision": String(revision),
      "content-type": "application/json",
    };
    try {
      const res = await fetch(path, {
        method,
        headers,
        body: body ? JSON.stringify(body) : undefined,
        cache: "no-store",
      });
      if (!res.ok)
        throw Error(
          res.status === 429
            ? "Wait a minute before retrying."
            : res.status === 403
              ? "Confirm your PGArbor password. If you joined through GitHub, set a password in Account security."
              : res.status === 409
                ? "Reopen Projects to check the current save and token limit."
                : "Could not update tokens. Refresh or sign in again.",
        );
      if (method === "DELETE") {
        const id = (body as { id: string }).id;
        if (issued?.id === id) show(undefined);
        set((keys) => keys?.filter((k) => k.id !== id));
      } else {
        const data = await res.json();
        if (data.reservation) {
          reserve(data.reservation);
          return;
        }
        reserve(undefined);
        set(data.keys);
        if (method === "POST" && data.token)
          show({ id: data.id, token: data.token });
      }
    } catch (e) {
      fail(
        e instanceof Error
          ? e.message
          : "Could not confirm the change. Check your tokens before retrying.",
      );
    } finally {
      lock(false);
    }
  }
  return (
    <section className="rounded-xl border p-3 text-sm min-w-0">
      <div className="flex items-center gap-2">
        <Button
          variant="ghost"
          size="sm"
          aria-expanded={open}
          disabled={busy || disabled}
          onClick={() => {
            show(undefined);
            if (!open) set(undefined);
            toggle(!open);
            if (!open) void sync();
          }}
        >
          {app ? (
            <>
              <KeyRound />
              {preview ? "Connect preview app" : "Connect an app"}
            </>
          ) : (
            <>
              <Radio />
              Connect monitoring
            </>
          )}
        </Button>
        {open && (
          <Button
            aria-label="Refresh tokens"
            size="icon"
            variant="outline"
            className="ml-auto"
            disabled={busy || disabled}
            onClick={() => void sync()}
          >
            <RefreshCw />
          </Button>
        )}
      </div>
      {preview && count > 0 && (
        <small className="block mt-1 text-muted-foreground">
          {count} {keys?.some((k) => k.paused_at) ? "configured" : "active"} app{" "}
          {count === 1 ? "connection" : "connections"}
        </small>
      )}
      {open && (
        <div className="mt-2 grid min-w-0 gap-3">
          {preview ? (
            <p>
              Use this connection on a trusted server. Access follows the
              selected branch names in this preview, including future saves.
              Each query uses your daily allowance. Closing or expiring this
              preview ends app access. Saving a new revision ends active
              reviews.
            </p>
          ) : app ? (
            <p>
              Server-side SQL for trusted apps. Static tokens last 24 hours.
              Access follows the selected branch names, including future saves.
              Each request uses your daily allowance. Keep tokens out of browser
              code.
            </p>
          ) : (
            <p>
              Send project health, backup timing and account usage to
              Prometheus, Grafana, OpenTelemetry or Datadog US1. Tokens last 30
              days. Keep two during rotation.
            </p>
          )}
          <div className="rounded-lg bg-muted p-3 break-all text-xs">
            <code className="select-all">
              https://pgarbor.vercel.app/api/free/{app ? "sql" : "metrics"}
            </code>
          </div>
          <Link
            className="underline"
            href={
              preview
                ? "/docs/platform/#connect-a-preview-app"
                : app
                  ? "/docs/platform/#connect-an-app"
                  : "/docs/platform/#connect-monitoring"
            }
            target="_blank"
            rel="noopener noreferrer"
          >
            {app
              ? "SQL API examples and limits ↗"
              : "Scrape configuration, dashboard and alerts ↗"}
          </Link>
          {!app && (
            <>
              <Link
                className="underline"
                target="_blank"
                rel="noopener noreferrer"
                href="/docs/platform/#monitor-with-github-actions"
              >
                Monitor with GitHub Actions ↗
              </Link>
              <WorkflowSetup health />
            </>
          )}
          {!app && (
            <Link
              className="underline"
              href="/docs/platform/#send-metrics-to-datadog"
              target="_blank"
              rel="noopener noreferrer"
            >
              Set up the Datadog US1 relay ↗
            </Link>
          )}
          {!app && (
            <Link
              className="underline"
              href="/docs/platform/#send-alerts-to-sentry"
              target="_blank"
              rel="noopener noreferrer"
            >
              Send alerts to Sentry ↗
            </Link>
          )}
          {app && (
            <Link
              className="underline"
              href="/docs/cloud-sdks/"
              target="_blank"
              rel="noopener noreferrer"
            >
              Install a client · Node, Python, Go or Rust ↗
            </Link>
          )}
          {error && (
            <p role="alert" className="text-red-700">
              {error}
            </p>
          )}
          {busy && <small role="status">Updating tokens…</small>}
          {keys?.map((k) => (
            <div
              key={k.id}
              className="flex flex-wrap items-center justify-between gap-2 border-t pt-2"
            >
              <div className="grid gap-1 min-w-0 break-all">
                <b>
                  {k.vercel ? "Vercel" : "Token"} {k.id.slice(0, 8)}
                </b>
                {app && (
                  <>
                    <small>
                      {k.branch_name
                        ? "Branch · " + k.branch_name
                        : "All branches"}
                    </small>
                    <small>
                      {k.writable ? "Can save changes" : "Discard changes"}
                    </small>
                    {k.paused_at && (
                      <strong className="text-amber-800 dark:text-amber-300">
                        Paused · Resume in Integrations
                      </strong>
                    )}
                    {k.daily_limit != null && k.used_today != null && (
                      <div className="grid gap-1 text-xs">
                        <strong>
                          {k.used_today} / {k.daily_limit} requests today
                        </strong>
                        <progress
                          aria-label="Connection requests today"
                          max={k.daily_limit}
                          value={Math.min(k.used_today, k.daily_limit)}
                          className="h-1.5 w-full accent-emerald-700"
                        />
                        {k.used_today >= k.daily_limit && (
                          <span>Limit reached · Resets at midnight UTC</span>
                        )}
                      </div>
                    )}
                  </>
                )}
                {k.vercel && (
                  <>
                    <small>
                      {k.vercel.team} ·{" "}
                      {k.vercel.deployment_id ? "Preview" : "Production"}
                    </small>
                    <small>{k.vercel.project_id}</small>
                    {k.vercel.deployment_id && (
                      <small>{k.vercel.deployment_id}</small>
                    )}
                    <label>
                      OIDC audience
                      <Input
                        readOnly
                        value={
                          "https://pgarbor.vercel.app/api/free/sql/" + k.id
                        }
                        onFocus={(e) => e.currentTarget.select()}
                      />
                    </label>
                  </>
                )}
                {app && (
                  <details className="text-sm break-normal">
                    <summary className="cursor-pointer font-medium">
                      Verify connection
                    </summary>
                    <div className="grid gap-2 py-2">
                      <label>
                        Grant ID
                        <Input
                          readOnly
                          value={k.id}
                          onFocus={(e) => e.currentTarget.select()}
                        />
                      </label>
                      <p>
                        Compare this ID with the one returned by{" "}
                        <a
                          href="/docs/cloud-sdks/#check-the-grant-in-your-app"
                          target="_blank"
                          rel="noreferrer"
                          className="underline"
                        >
                          your SDK ↗
                        </a>{" "}
                        before sending SQL. The ID alone cannot connect.
                      </p>
                      {!k.vercel && !k.writable && k.branch_name && (
                        <div className="grid gap-2 rounded-lg border p-3">
                          <strong>Connect an AI assistant</strong>
                          <p>
                            From a trusted PGArbor checkout, run{" "}
                            <code>mise run cloud-mcp</code> once. Then print
                            your client configuration.
                          </p>
                          {["codex", "claude"].map((host) => (
                            <code
                              className="block break-all select-all text-xs"
                              key={host}
                            >
                              mise run cloud-mcp -- {host} {k.id}
                            </code>
                          ))}
                          <a
                            className="underline"
                            href="/docs/agents/#inspect-a-cloud-branch"
                            target="_blank"
                            rel="noreferrer"
                          >
                            Configure the token and inspect this branch ↗
                          </a>
                        </div>
                      )}
                      <p>
                        Set{" "}
                        <code>
                          {k.vercel
                            ? "PGARBOR_CHECK_OIDC"
                            : "PGARBOR_SQL_TOKEN"}
                        </code>{" "}
                        on your server. Run <code>node check.mjs</code> with
                        Node 22+ to match this grant. The file contains no
                        secret.
                      </p>
                      <p>
                        Add <code>--query</code> to test{" "}
                        <b>{k.branch_name ?? "main"}</b> with one SQL request.
                        Changes are discarded.
                      </p>
                      <button
                        type="button"
                        className="justify-self-start underline"
                        onClick={() => {
                          const code = connectionCheck(
                            k.id,
                            Boolean(preview),
                            k.branch_name ?? null,
                            Boolean(k.writable),
                            Boolean(k.vercel),
                          );
                          const link = document.createElement("a");
                          link.href = URL.createObjectURL(
                            new Blob([code], { type: "text/javascript" }),
                          );
                          link.download = "check.mjs";
                          link.click();
                          setTimeout(
                            () => URL.revokeObjectURL(link.href),
                            1000,
                          );
                        }}
                      >
                        Download check.mjs
                      </button>
                      <a
                        className="underline"
                        href="/docs/cloud-sdks/#verify-a-connection"
                        target="_blank"
                        rel="noreferrer"
                      >
                        Troubleshooting ↗
                      </a>
                    </div>
                  </details>
                )}
                <small>Expires {date(k.expires)}</small>
                <small>
                  {k.last_read
                    ? (app ? "Last request " : "Last scrape ") +
                      date(k.last_read)
                    : app
                      ? "No requests yet"
                      : "No scrapes yet"}
                </small>
              </div>
              <Button
                size="sm"
                variant="outline"
                disabled={busy || disabled}
                onClick={() => {
                  if (
                    confirm(
                      "Revoke access " +
                        k.id.slice(0, 8) +
                        (app
                          ? "? Apps using it will lose access."
                          : "? Collectors using it will stop receiving metrics."),
                    )
                  )
                    void sync("DELETE", { id: k.id });
                }}
              >
                Revoke
              </Button>
            </div>
          ))}
          {issued ? (
            <div className="grid min-w-0 gap-2 rounded-lg border border-amber-300 bg-amber-50 p-3">
              <strong>Save token {issued.id.slice(0, 8)} now</strong>
              <small>
                Store this value in a private secret file. Closing this panel
                hides it permanently.
              </small>
              <Input
                aria-label={app ? "New SQL token" : "New metrics token"}
                readOnly
                autoComplete="off"
                type="password"
                value={issued.token}
                onFocus={(e) => e.currentTarget.select()}
              />
              <div className="flex flex-wrap gap-2">
                <Button
                  size="sm"
                  onClick={async () => {
                    try {
                      await navigator.clipboard.writeText(issued.token);
                      mark(true);
                    } catch {
                      fail("Select and copy the token manually.");
                    }
                  }}
                >
                  <Copy />
                  {copied ? "Copied" : "Copy token"}
                </Button>
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => show(undefined)}
                >
                  Done
                </Button>
              </div>
            </div>
          ) : keys && keys.length < 2 ? (
            <form
              className="flex flex-wrap gap-2"
              onSubmit={(event) => {
                event.preventDefault();
                const form = new FormData(event.currentTarget);
                const password = form.get("password");
                const branch = form.get("branch");
                if (app && (!branch || typeof branch !== "string")) return;
                const writable = form.has("save");
                const cap = form.get("daily_limit");
                if (cap && branch === "*") {
                  fail("Choose a single branch to set a daily request limit.");
                  return;
                }
                const vercel = federated
                  ? {
                      team: form.get("team"),
                      team_id: form.get("team_id"),
                      project_id: form.get("project_id"),
                      ...(preview
                        ? { deployment_id: form.get("deployment_id") }
                        : {}),
                    }
                  : undefined;
                event.currentTarget.reset();
                federate(false);
                void sync(
                  "POST",
                  app
                    ? {
                        password,
                        vercel,
                        ...(branch === "*"
                          ? { writable }
                          : {
                              access: {
                                branch,
                                writable,
                                daily_limit: cap ? Number(cap) : undefined,
                              },
                            }),
                        reservation:
                          preview && vercel ? reservation : undefined,
                      }
                    : { password },
                );
              }}
            >
              {app && (
                <div className="grid gap-2 w-full min-w-0">
                  <label>
                    <input
                      type="checkbox"
                      checked={federated}
                      onChange={(e) => federate(e.target.checked)}
                    />{" "}
                    Use Vercel identity
                  </label>
                  {federated && (
                    <>
                      <p className="text-xs">
                        {preview
                          ? "Only this exact Vercel preview deployment can access the copy."
                          : "All production deployments of this Vercel project can access this database for 30 days."}{" "}
                        Trust only code you control, including builds.{" "}
                        <Link
                          href="/docs/platform/#connect-vercel-without-a-stored-token"
                          target="_blank"
                          className="underline"
                        >
                          Setup guide ↗
                        </Link>
                      </p>
                      {preview && (
                        <div className="grid min-w-0 gap-2 rounded-md border p-3">
                          <strong>1. Configure the preview</strong>
                          {reservation ? (
                            <label>
                              Reserved audience
                              <Input
                                readOnly
                                value={
                                  "https://pgarbor.vercel.app/api/free/sql/" +
                                  reservation
                                }
                                onFocus={(e) => e.currentTarget.select()}
                              />
                            </label>
                          ) : (
                            <Button
                              type="button"
                              variant="outline"
                              disabled={busy || disabled}
                              onClick={() =>
                                void sync("POST", { reserve: true })
                              }
                            >
                              Reserve audience
                            </Button>
                          )}
                          <p>
                            Set PGARBOR_AUDIENCE for this deployment and deploy
                            your app. Reserving again returns the same unused
                            value. Access stays off until you authorize.
                          </p>
                          <strong>2. Authorize the deployed app</strong>
                        </div>
                      )}
                      <label>
                        Team slug
                        <Input
                          name="team"
                          required
                          pattern="[a-z0-9][a-z0-9\-]{0,62}"
                          placeholder="my-team"
                        />
                      </label>
                      <label>
                        Team ID
                        <Input
                          name="team_id"
                          required
                          pattern="team_[a-zA-Z0-9]{8,64}"
                          placeholder="team_…"
                        />
                      </label>
                      <label>
                        Project ID
                        <Input
                          name="project_id"
                          required
                          pattern="prj_[a-zA-Z0-9]{8,64}"
                          placeholder="prj_…"
                        />
                      </label>
                      {preview && (
                        <label>
                          Deployment ID
                          <Input
                            name="deployment_id"
                            required
                            pattern="dpl_[a-zA-Z0-9]{8,64}"
                            placeholder="dpl_…"
                          />
                        </label>
                      )}
                    </>
                  )}
                </div>
              )}
              {app && (
                <div className="grid w-full min-w-0 gap-2">
                  <label className="grid gap-1">
                    Branch access
                    <select
                      name="branch"
                      defaultValue="main"
                      disabled={busy}
                      className="w-full min-w-0 rounded-md border bg-white p-2 text-sm"
                    >
                      {branches.map((name) => (
                        <option key={name} value={name}>
                          {name}
                        </option>
                      ))}
                      <option value="*">
                        All branches, including future branches
                      </option>
                    </select>
                  </label>
                  <label className="grid gap-1">
                    Daily SQL request limit
                    <Input
                      name="daily_limit"
                      type="number"
                      min={1}
                      max={120}
                      step={1}
                      placeholder="Optional · 1 to 120"
                    />
                  </label>
                  <p className="text-xs text-muted-foreground">
                    For one branch only. Leave blank to share the full account
                    allowance. Each admitted batch counts, including failures.
                    Resets at midnight UTC.
                  </p>
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    disabled={busy || disabled}
                    onClick={() => void loadBranches()}
                  >
                    Load saved branches
                  </Button>
                  <small>
                    Loads the saved file in this browser. A grant follows the
                    name even if the branch is replaced.
                  </small>
                  <label>
                    <input type="checkbox" name="save" /> Allow saves within
                    this scope, including destructive changes
                  </label>
                </div>
              )}
              <Input
                type="password"
                name="password"
                autoComplete="current-password"
                className="min-w-32 flex-1"
                aria-label={app ? "SQL token password" : "Monitoring password"}
                placeholder="PGArbor password"
                required
              />
              <Button
                type="submit"
                disabled={
                  busy ||
                  disabled ||
                  Boolean(preview && federated && !reservation)
                }
              >
                {federated
                  ? "Authorize Vercel"
                  : app
                    ? "Create SQL token"
                    : "Create metrics token"}
              </Button>
            </form>
          ) : (
            keys && (
              <small>
                Revoke unused access before creating another connection.
              </small>
            )
          )}
        </div>
      )}
    </section>
  );
}
