// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { GitPullRequest, Copy } from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

type Connection = {
  id: string;
  repository: string;
  repository_id: string;
  repository_owner_id: string;
  expires: number;
  previews: number;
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
  const [connection, set] = useState<Connection | null>();
  const [busy, lock] = useState(false);
  const [open, toggle] = useState(false);
  const [error, fail] = useState("");
  const [copied, mark] = useState(false);
  const headers = {
    "content-type": "application/json",
    "x-workspace-owner": owner,
    "x-revision": String(revision),
  };
  async function sync(method = "GET", body?: object) {
    lock(true);
    fail("");
    mark(false);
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
                : "Check the repository details or refresh Projects.",
          );
      }
      const res = await fetch(url, { headers, cache: "no-store" });
      if (!res.ok) throw Error("Refresh Projects and sign in again.");
      set((await res.json()).connection);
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
              Allow one trusted workflow to run SQL on a disposable copy of main
              for 30 days. It can read data and use your daily quota. Writes are
              discarded.
            </DialogDescription>
          </DialogHeader>
          {error && (
            <p role="alert" className="text-red-700">
              {error}
            </p>
          )}
          {connection === undefined ? (
            <p>{busy ? "Loading connection…" : "Connection unavailable."}</p>
          ) : connection ? (
            <>
              <div className="rounded-lg bg-muted p-3 grid gap-1 break-all">
                <strong>{connection.repository}</strong>
                <small>
                  PR previews {connection.previews ? "enabled" : "off"}
                </small>
                <small>
                  Repository {connection.repository_id} · Owner{" "}
                  {connection.repository_owner_id}
                </small>
                <small>
                  Expires {new Date(connection.expires * 1000).toLocaleString()}
                </small>
                <label className="grid gap-1 mt-2">
                  Connection ID
                  <Input readOnly value={connection.id} />
                </label>
                <Button
                  variant="outline"
                  onClick={async () => {
                    try {
                      await navigator.clipboard.writeText(connection.id);
                      mark(true);
                    } catch {
                      fail("Select the ID to copy it manually.");
                    }
                  }}
                >
                  <Copy />
                  {copied ? "Copied" : "Copy ID"}
                </Button>
              </div>
              <Button
                disabled={busy}
                variant="destructive"
                onClick={() => {
                  if (
                    confirm(
                      "Revoke this connection and delete its PR previews?",
                    )
                  )
                    void sync("DELETE", { id: connection.id });
                }}
              >
                Revoke access
              </Button>
            </>
          ) : (
            <form
              className="grid gap-3"
              onSubmit={(e) => {
                e.preventDefault();
                const data = Object.fromEntries(new FormData(e.currentTarget));
                e.currentTarget.reset();
                void sync("POST", data);
              }}
            >
              <label>
                Repository
                <Input
                  name="repository"
                  required
                  placeholder="owner/repository"
                  maxLength={140}
                />
              </label>
              <div className="grid grid-cols-2 gap-2">
                <label>
                  Repository ID
                  <Input
                    name="repository_id"
                    inputMode="numeric"
                    required
                    pattern="[1-9][0-9]{0,19}"
                  />
                </label>
                <label>
                  Owner ID
                  <Input
                    name="repository_owner_id"
                    inputMode="numeric"
                    required
                    pattern="[1-9][0-9]{0,19}"
                  />
                </label>
              </div>
              <label>
                Account password
                <Input
                  name="password"
                  autoComplete="current-password"
                  required
                  type="password"
                />
              </label>
              <label className="flex gap-2 items-start text-sm">
                <input type="checkbox" name="previews" className="mt-1" /> Allow
                pgarbor-preview.yml to create and delete private PR previews.
                This workflow cannot query data.
              </label>
              <Button type="submit" disabled={busy}>
                Connect repository
              </Button>
            </form>
          )}
          <p className="text-sm text-muted-foreground">
            Use manual runs of <code>pgarbor-cloud.yml</code> on main in the{" "}
            <code>pgarbor-cloud</code> environment for SQL. Protect that
            environment before connecting.
          </p>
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
