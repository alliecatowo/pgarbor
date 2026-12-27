// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Monitor, MonitorCheck, RefreshCw, ShieldCheck } from "lucide-react";
import { client } from "@/lib/auth-client";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "./ui/dialog";

type SignIn = {
  browser: string;
  current: boolean;
  started: string;
  expires: string;
};

function date(iso: string) {
  return (
    <time dateTime={iso}>
      {new Date(iso).toLocaleString(undefined, {
        dateStyle: "medium",
        timeStyle: "short",
      })}
    </time>
  );
}

export default function Sessions({ sessionId }: { sessionId: string }) {
  const [rows, setRows] = useState<SignIn[]>([]);
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  async function refresh(revoke = false) {
    setBusy(true);
    setError("");
    setNotice("");
    setConfirm(false);
    let ended = false;
    try {
      if (revoke) {
        const current = await client.getSession();
        if (current.data?.session.id !== sessionId) {
          setError(
            "Your sign-in changed. Close this panel and check your account.",
          );
          setRows([]);
          return;
        }
        const result = await client.revokeOtherSessions();
        if (!result.data?.status) throw Error();
        ended = true;
        setNotice("Other sessions signed out.");
      }
      const result = await fetch("/api/directory/sessions", {
        cache: "no-store",
      });
      if (result.status === 401 || result.status === 403) {
        setRows([]);
        setError(
          "Sign in again to review your sessions. Save any unsaved work first.",
        );
        return;
      }
      if (!result.ok) throw Error();
      setRows((await result.json()).sessions);
    } catch {
      setRows([]);
      setError(
        revoke && !ended
          ? "Couldn’t confirm sign-out. Refresh to check which sessions remain."
          : "Couldn’t load sessions. Try refreshing.",
      );
    } finally {
      setBusy(false);
    }
  }
  return (
    <Dialog
      onOpenChange={(open) => {
        if (open && !busy) void refresh();
      }}
    >
      <DialogTrigger render={<Button variant="outline" />}>
        <ShieldCheck />
        Sessions
      </DialogTrigger>
      <DialogContent className="max-h-[90dvh] overflow-y-auto sm:max-w-md">
        <DialogHeader>
          <DialogTitle>Active sessions</DialogTitle>
          <DialogDescription>
            Across your organizations on this host. Times are local. Browser
            names are estimates.
          </DialogDescription>
        </DialogHeader>
        <div className="flex items-center justify-between">
          <span role="status" className="font-medium">
            {busy
              ? "Checking sessions…"
              : notice ||
                (rows.length === 1
                  ? "Only this session"
                  : rows.length
                    ? rows.length + " active sessions"
                    : "")}
          </span>
          <Button
            size="sm"
            variant="ghost"
            disabled={busy}
            onClick={() => refresh()}
          >
            <RefreshCw />
            Refresh
          </Button>
        </div>
        {error && (
          <p role="alert" className="text-destructive">
            {error}
          </p>
        )}
        {rows.length > 0 && (
          <ul className="max-h-[38dvh] overflow-y-auto divide-y rounded-xl border">
            {rows.map((row, i) => (
              <li key={i} className="flex gap-3 p-3">
                {row.current ? (
                  <MonitorCheck className="size-5 text-emerald-700" />
                ) : (
                  <Monitor className="size-5 text-muted-foreground" />
                )}
                <div>
                  <div className="flex flex-wrap items-center gap-2 font-medium">
                    {row.browser}
                    {row.current && (
                      <span className="rounded-md bg-emerald-100 px-2 py-0.5 text-xs text-emerald-900">
                        This session
                      </span>
                    )}
                  </div>
                  <p className="mt-1 text-xs text-muted-foreground">
                    Signed in {date(row.started)}
                  </p>
                  <p className="text-xs text-muted-foreground">
                    Expires {date(row.expires)}
                  </p>
                </div>
              </li>
            ))}
          </ul>
        )}
        {rows.length > 1 &&
          (confirm ? (
            <div className="space-y-3">
              <p>
                This keeps you signed in here. Other PGArbor sessions lose
                access on their next request. Your identity provider stays
                signed in.
              </p>
              <div className="flex flex-wrap justify-end gap-2">
                <Button variant="outline" onClick={() => setConfirm(false)}>
                  Cancel
                </Button>
                <Button variant="destructive" onClick={() => refresh(true)}>
                  Confirm sign-out
                </Button>
              </div>
            </div>
          ) : (
            <Button
              variant="outline"
              disabled={busy}
              onClick={() => setConfirm(true)}
            >
              Sign out other sessions
            </Button>
          ))}
      </DialogContent>
    </Dialog>
  );
}
