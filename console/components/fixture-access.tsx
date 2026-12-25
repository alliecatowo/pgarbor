// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";

import { useState } from "react";
import { Copy, Workflow, Pause, Play } from "lucide-react";
import { toast } from "sonner";
import { Button } from "./ui/button";
import { Badge } from "./ui/badge";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "./ui/dialog";

export type FixtureState = {
  paused: boolean;
  revision: number;
  workflow: {
    repository: string;
    workflow: string;
    environment: string;
    event: string;
  } | null;
};

export function FixtureAccess({
  id,
  name,
  team,
  ci,
  refresh,
}: {
  id: string;
  name: string;
  team: string;
  ci: FixtureState;
  refresh: () => Promise<unknown>;
}) {
  const [open, setOpen] = useState(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const root = "/api/teams/" + encodeURIComponent(team);
  const { paused, workflow, revision } = ci;
  async function change() {
    if (pending) return;
    setPending(true);
    setError("");
    try {
      const response = await fetch(root + "/projects", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          action: "fixture-access",
          id,
          paused: !paused,
          revision,
        }),
      });
      if (!response.ok) {
        setError(
          (await response.json().catch(() => null))?.message ||
            "Could not change CI access.",
        );
        await refresh();
        return;
      }
      await refresh();
      toast.success(paused ? "CI pause removed" : "CI downloads paused");
      setOpen(false);
    } catch {
      setError(
        "Could not confirm CI access. Refresh the project before trying again.",
      );
    } finally {
      setPending(false);
    }
  }
  return (
    <Dialog
      open={open}
      onOpenChange={(value) => {
        if (!pending) {
          setError("");
          setOpen(value);
        }
      }}
    >
      <DialogTrigger render={<Button variant="outline" />}>
        <Workflow />
        {paused ? "CI paused" : "CI access"}
      </DialogTrigger>
      <DialogContent className="max-h-[90dvh] overflow-y-auto sm:max-w-md">
        <DialogHeader>
          <DialogTitle>GitHub Actions access</DialogTitle>
          <DialogDescription className="break-words">
            Control workflow downloads of {name}. Manual downloads and copies
            stay available.
          </DialogDescription>
        </DialogHeader>
        <section className="grid gap-3 rounded-xl border p-4 text-sm">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="font-medium">Fixture endpoint</span>
            <Badge variant={paused ? "destructive" : "secondary"}>
              {paused
                ? "Paused"
                : workflow
                  ? "Rule configured"
                  : "No matching rule"}
            </Badge>
          </div>
          {workflow ? (
            <dl className="grid gap-2">
              {Object.entries({
                Repository: workflow.repository,
                Workflow: workflow.workflow,
                Environment: workflow.environment,
                Trigger: workflow.event,
              }).map(([label, value]) => (
                <div
                  key={label}
                  className="flex flex-wrap justify-between gap-x-3"
                >
                  <dt className="text-muted-foreground">{label}</dt>
                  <dd className="min-w-0 break-all font-mono text-xs">
                    {value}
                  </dd>
                </div>
              ))}
            </dl>
          ) : (
            <p className="text-muted-foreground">
              An operator must approve a repository, workflow and environment
              before GitHub can download this file.
            </p>
          )}
          <Button
            variant="outline"
            onClick={async () => {
              try {
                await navigator.clipboard.writeText(
                  window.location.origin + root + "/fixtures/" + id,
                );
                toast.success("CI URL copied");
              } catch {
                toast.error("Clipboard unavailable");
              }
            }}
          >
            <Copy /> Copy CI URL
          </Button>
        </section>
        <p className="text-sm text-muted-foreground">
          {paused
            ? "Resuming allows new GitHub identities to use the operator’s rule. It cannot grant access by itself."
            : "Pausing blocks new workflow downloads. Runs that already received the file can keep using it."}
        </p>
        {error && (
          <p role="alert" className="text-sm text-destructive">
            {error}
          </p>
        )}
        <Button disabled={pending} onClick={() => void change()}>
          {paused ? <Play /> : <Pause />}
          {pending
            ? "Saving…"
            : paused
              ? "Resume CI downloads"
              : "Pause CI downloads"}
        </Button>
      </DialogContent>
    </Dialog>
  );
}
