// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import useSWR, { useSWRConfig } from "swr";
import { PauseCircle, PlayCircle, RefreshCw } from "lucide-react";
import type { PauseState } from "@/lib/owner-pause";
import { Button } from "./ui/button";
import { Badge } from "./ui/badge";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";
import { usageKey } from "./usage";

export function OwnerPause({
  org,
  user,
  name,
}: {
  org: string;
  user: string;
  name: string;
}) {
  const url = "/api/organizations/" + encodeURIComponent(org) + "/pause";
  const { mutate: refresh } = useSWRConfig();
  const { data, error, mutate, isValidating } = useSWR<PauseState | null>(
    [url, user],
    async () => {
      const response = await fetch(url, { cache: "no-store" });
      if (response.status === 404) return null;
      if (!response.ok) throw Error();
      return response.json();
    },
    { refreshInterval: 30000, dedupingInterval: 0, shouldRetryOnError: false },
  );
  const [intent, setIntent] = useState<{
    paused: boolean;
    revision: number;
  } | null>(null);
  const [saving, setSaving] = useState(false);
  const [message, setMessage] = useState("");
  const current = data?.changes[0];
  const restricted = data?.stack || data?.operator;
  const paused = !!current?.paused;
  async function change() {
    if (!intent || saving) return;
    setSaving(true);
    setMessage("");
    try {
      const response = await fetch(url, {
        method: "PUT",
        headers: {
          "x-pgarbor-revision": String(intent.revision),
          "x-pgarbor-mode": intent.paused ? "pause" : "resume",
        },
      });
      if (response.status === 409)
        setMessage(
          "Access changed. Review the latest settings before trying again.",
        );
      else if (!response.ok)
        setMessage(
          "Could not change access. Check your owner role and refresh.",
        );
      await Promise.all([
        mutate(),
        refresh(usageKey(org, user)),
        refresh(
          (key) =>
            Array.isArray(key) &&
            key[1] === org &&
            key[2] === user &&
            typeof key[0] === "string" &&
            key[0].startsWith("/api/teams/"),
        ),
      ]);
    } catch {
      setMessage("Refresh to verify whether access changed.");
    } finally {
      setSaving(false);
      setIntent(null);
    }
  }
  if (data === null && !error) return null;
  return (
    <section
      className="panel p-5 space-y-3"
      aria-label="Organization project access"
    >
      <div className="flex items-center gap-2 flex-wrap">
        <h2>Project access</h2>
        <Badge variant="secondary">
          {error || !data
            ? "Unknown"
            : restricted || paused
              ? "Export only"
              : "Active"}
        </Badge>
        <Button
          className="ml-auto"
          variant="ghost"
          size="icon-sm"
          aria-label="Refresh project access"
          onClick={() => {
            setMessage("");
            void mutate();
          }}
        >
          <RefreshCw className={isValidating ? "animate-spin" : ""} />
        </Button>
      </div>
      {error ? (
        <p role="alert">Cannot verify project access. Refresh to retry.</p>
      ) : (
        data && (
          <>
            <p className="text-sm text-muted-foreground break-words">
              All teams in <b>{name}</b>.{" "}
              {restricted
                ? (data.stack
                    ? "The stack is in export-only mode."
                    : "An operator paused this organization.") +
                  (paused
                    ? " Your organization’s pause also remains in place."
                    : "")
                : paused
                  ? "New work is paused. Authorized downloads remain available."
                  : "Pause new project work, server SQL and review access across this organization."}
            </p>
            {!restricted && (
              <Button
                variant="outline"
                disabled={saving}
                onClick={() =>
                  setIntent({
                    paused: !paused,
                    revision: current?.revision ?? 0,
                  })
                }
              >
                {paused ? <PlayCircle /> : <PauseCircle />}
                {paused ? "Resume projects" : "Pause projects"}
              </Button>
            )}
            {!!data.changes.length && (
              <details className="text-xs">
                <summary className="cursor-pointer">
                  Recent owner changes
                </summary>
                <ol className="divide-y">
                  {data.changes.map((c) => (
                    <li
                      key={c.revision}
                      className="flex flex-wrap justify-between gap-2 py-2"
                    >
                      <b>
                        {c.paused ? "Paused" : "Resumed"} ·{" "}
                        {c.mine ? "You" : "Another owner"}
                      </b>
                      <time dateTime={c.at}>
                        {c.at.slice(0, 19).replace("T", " ")} UTC
                      </time>
                    </li>
                  ))}
                </ol>
              </details>
            )}
          </>
        )
      )}
      {message && (
        <p role="alert" className="text-sm">
          {message}
        </p>
      )}
      <Dialog
        open={!!intent}
        onOpenChange={(v) => {
          if (!v && !saving) setIntent(null);
        }}
      >
        <DialogContent className="grid-cols-[minmax(0,1fr)]">
          <DialogHeader>
            <DialogTitle>
              {intent?.paused ? "Pause every team?" : "Resume every team?"}
            </DialogTitle>
            <DialogDescription className="break-words">
              <b>{name}</b> ·{" "}
              {intent?.paused
                ? "Stop new builds, copies, retries, server SQL, reviews and CI downloads. Accepted work can finish. Authorized team members can still export ready snapshots."
                : "Lift the owner pause for all teams. Existing team limits and fixture restrictions still apply."}
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-wrap justify-end gap-2">
            <Button
              variant="outline"
              disabled={saving}
              onClick={() => setIntent(null)}
            >
              Cancel
            </Button>
            <Button
              disabled={
                saving ||
                !!error ||
                !data ||
                !!restricted ||
                intent?.revision !== (current?.revision ?? 0)
              }
              onClick={change}
            >
              {intent?.paused ? "Confirm pause" : "Confirm resume"}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </section>
  );
}
