// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Download, Trash2 } from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";
import { Button } from "./ui/button";

type Impact = {
  guard: string;
  apps: { name: string; branch: string | null; save: boolean }[];
  reviews: {
    name: string;
    team: string;
    decision: "approved" | "changes" | null;
  }[];
  reserved: boolean;
  imported: string | null;
  plan: string | null;
};

export function RemovePreview({
  id,
  label,
  revision,
  pr,
  receipt,
  headers,
  disabled,
  download,
  removed,
}: {
  id: string;
  label: string;
  revision: number;
  pr: boolean;
  receipt: boolean;
  headers: Record<string, string>;
  disabled: boolean;
  download: () => Promise<void>;
  removed: () => void;
}) {
  const [open, toggle] = useState(false);
  const [busy, lock] = useState(false);
  const [impact, set] = useState<Impact>();
  const [error, fail] = useState("");
  const path = "/api/free/previews/removal?id=" + encodeURIComponent(id);
  async function review() {
    toggle(true);
    lock(true);
    fail("");
    set(undefined);
    try {
      const response = await fetch(path, { headers, cache: "no-store" });
      if (!response.ok) throw Error();
      const result = await response.json();
      if (!result.guard) throw Error();
      set(result);
    } catch {
      fail(
        "Could not check this revision. Cancel and refresh the preview list.",
      );
    } finally {
      lock(false);
    }
  }
  async function remove() {
    if (!impact || busy) return;
    lock(true);
    fail("");
    try {
      const response = await fetch(path, {
        method: "DELETE",
        headers,
        body: JSON.stringify({ guard: impact.guard }),
      });
      if (response.status === 409) {
        set(undefined);
        fail(
          "Preview or access changed. Review the latest details before deleting.",
        );
        return;
      }
      if (response.status !== 204) throw Error();
      toggle(false);
      removed();
    } catch {
      set(undefined);
      fail(
        "Deletion unconfirmed. Cancel and refresh the preview list before trying again.",
      );
    } finally {
      lock(false);
    }
  }
  return (
    <Dialog
      open={open}
      onOpenChange={(value) => {
        if (!busy) toggle(value);
      }}
    >
      <Button
        size="icon"
        aria-label={"Delete " + label}
        variant="ghost"
        disabled={disabled || busy}
        onClick={review}
      >
        <Trash2 />
      </Button>
      <DialogContent className="grid-cols-1 max-h-[90dvh] overflow-y-auto sm:max-w-md">
        <DialogHeader>
          <DialogTitle className="break-all pr-6">Delete {label}?</DialogTitle>
          <DialogDescription>
            Revision {revision} and all changes in this copy will be lost. Your
            source project stays unchanged.
          </DialogDescription>
        </DialogHeader>
        {busy && !impact && (
          <p role="status">Checking access and pending work…</p>
        )}
        {error && (
          <p role="alert" className="text-destructive">
            {error}
          </p>
        )}
        {impact && (
          <>
            <div className="grid gap-2 min-w-0 rounded-lg border p-3 break-words">
              <strong>Access that will end</strong>
              {!impact.apps.length && !impact.reviews.length && (
                <p>No active app connections or reviewers.</p>
              )}
              {impact.apps.map((app, i) => (
                <p key={i} className="break-all">
                  {app.name} · {app.branch ?? "All branches"} ·{" "}
                  {app.save ? "Can save" : "Read only"}
                </p>
              ))}
              {impact.reserved && (
                <p>The unused Vercel audience reservation will be removed.</p>
              )}
              {impact.reviews.map((r, i) => (
                <p key={i} className="break-all">
                  {r.name} · {r.team} ·{" "}
                  {r.decision === "approved"
                    ? "Approved"
                    : r.decision === "changes"
                      ? "Changes requested"
                      : "Pending"}
                </p>
              ))}
              {!!impact.reviews.length && (
                <p>
                  Save review notes and decisions separately before deleting.
                </p>
              )}
            </div>
            {pr && (
              <p>
                GitHub checks targeting this copy will fail. The pull request
                and repository connection stay open.
              </p>
            )}
            {impact.plan && (
              <p className="break-all">
                The staged migration on {impact.plan} will be discarded.
              </p>
            )}
            {impact.imported && (
              <p>
                Imported SQL from commit {impact.imported.slice(0, 12)} will be
                discarded.
              </p>
            )}
            {receipt && (
              <p>Export the migration receipt separately if you need it.</p>
            )}
            <Button
              variant="outline"
              className="min-w-0 px-2 text-xs sm:text-sm"
              disabled={busy}
              onClick={async () => {
                lock(true);
                fail("");
                try {
                  await download();
                } catch {
                  fail(
                    "Download failed. Check the saved revision before continuing.",
                  );
                  set(undefined);
                } finally {
                  lock(false);
                }
              }}
            >
              <Download />
              Download saved database
            </Button>
          </>
        )}
        <div className="flex flex-wrap justify-end gap-2">
          <Button
            variant="outline"
            disabled={busy}
            onClick={() => toggle(false)}
          >
            Cancel
          </Button>
          {impact ? (
            <Button variant="destructive" disabled={busy} onClick={remove}>
              Delete preview
            </Button>
          ) : (
            !busy && <Button onClick={review}>Review again</Button>
          )}
        </div>
      </DialogContent>
    </Dialog>
  );
}
