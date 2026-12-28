// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import Link from "next/link";
import { KeyRound, Radio, Copy, RefreshCw } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

type Key = {
  writable?: number;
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
  const [open, toggle] = useState(false);
  const [keys, set] = useState<Key[]>();
  const count = keys?.length ?? initialTokens;
  const [issued, show] = useState<{ id: string; token: string }>();
  const [error, fail] = useState("");
  const [busy, lock] = useState(false);
  const [copied, mark] = useState(false);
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
        set(data.keys);
        if (method === "POST") show({ id: data.id, token: data.token });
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
          {count} active app {count === 1 ? "token" : "tokens"}
        </small>
      )}
      {open && (
        <div className="mt-2 grid min-w-0 gap-3">
          {preview ? (
            <p>
              Use this token on a trusted server. It covers all branches and
              future saves of this copy only. Each query uses your daily
              allowance. Closing or expiring this preview ends app access.
              Saving a new revision ends active reviews.
            </p>
          ) : app ? (
            <p>
              Server-side SQL for trusted apps. Tokens last 24 hours and cover
              every branch, including future saves. Each request uses your daily
              allowance. Keep tokens out of browser code.
            </p>
          ) : (
            <p>
              Send project health, backup timing and account usage to
              Prometheus, Grafana or OpenTelemetry. Tokens last 30 days. Keep
              two during rotation.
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
              <div className="grid gap-1">
                <b>Token {k.id.slice(0, 8)}</b>
                {app && (
                  <small>
                    {k.writable ? "Can save changes" : "Discard changes"}
                  </small>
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
                      "Revoke token " +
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
                event.currentTarget.reset();
                void sync(
                  "POST",
                  app ? { password, writable: form.has("save") } : { password },
                );
              }}
            >
              {app && (
                <label className="w-full">
                  <input type="checkbox" name="save" /> Allow saves on all
                  {preview ? "preview branches" : "branches"}, including
                  destructive changes
                </label>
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
              <Button type="submit" disabled={busy || disabled}>
                {app ? "Create SQL token" : "Create metrics token"}
              </Button>
            </form>
          ) : (
            keys && (
              <small>Revoke an unused token before creating another.</small>
            )
          )}
        </div>
      )}
    </section>
  );
}
