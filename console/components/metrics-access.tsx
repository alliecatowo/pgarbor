// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import Link from "next/link";
import { Radio, Copy, RefreshCw } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

type Key = { id: string; expires: number; last_read: number | null };
const path = "/api/free/metrics/access";
const date = (time: number) => new Date(time * 1000).toLocaleString();
export default function MetricsAccess({
  owner,
  revision,
}: {
  owner: string;
  revision: number;
}) {
  const [open, toggle] = useState(false);
  const [keys, set] = useState<Key[]>();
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
                : "Could not update monitoring. Refresh or sign in again.",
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
          disabled={busy}
          onClick={() => {
            show(undefined);
            set(undefined);
            toggle(!open);
            if (!open) void sync();
          }}
        >
          <Radio />
          Connect monitoring
        </Button>
        {open && (
          <Button
            aria-label="Refresh tokens"
            size="icon"
            variant="outline"
            className="ml-auto"
            disabled={busy}
            onClick={() => void sync()}
          >
            <RefreshCw />
          </Button>
        )}
      </div>
      {open && (
        <div className="mt-2 grid min-w-0 gap-3">
          <p>
            Send project health and account usage to Prometheus, Grafana or
            OpenTelemetry. Tokens last 30 days. Keep two during rotation.
          </p>
          <div className="rounded-lg bg-muted p-3 break-all text-xs">
            <code className="select-all">
              https://pgarbor.vercel.app/api/free/metrics
            </code>
          </div>
          <Link
            className="underline"
            href="/docs/platform/#connect-monitoring"
            target="_blank"
            rel="noopener noreferrer"
          >
            Scrape configuration, dashboard and alerts ↗
          </Link>
          {error && (
            <p role="alert" className="text-red-700">
              {error}
            </p>
          )}
          {busy && <small role="status">Updating monitoring…</small>}
          {keys?.map((k) => (
            <div
              key={k.id}
              className="flex flex-wrap items-center justify-between gap-2 border-t pt-2"
            >
              <div className="grid gap-1">
                <b>Token {k.id.slice(0, 8)}</b>
                <small>Expires {date(k.expires)}</small>
                <small>
                  {k.last_read
                    ? "Last scrape " + date(k.last_read)
                    : "No scrapes yet"}
                </small>
              </div>
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() => {
                  if (
                    confirm(
                      "Revoke token " +
                        k.id.slice(0, 8) +
                        "? Collectors using it will stop receiving metrics.",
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
                Store this value in your collector’s secret file. Closing this
                panel hides it permanently.
              </small>
              <Input
                aria-label="New metrics token"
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
                const password = new FormData(event.currentTarget).get(
                  "password",
                );
                event.currentTarget.reset();
                void sync("POST", { password });
              }}
            >
              <Input
                type="password"
                name="password"
                autoComplete="current-password"
                className="min-w-32 flex-1"
                aria-label="Monitoring password"
                placeholder="PGArbor password"
                required
              />
              <Button type="submit" disabled={busy}>
                Create metrics token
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
