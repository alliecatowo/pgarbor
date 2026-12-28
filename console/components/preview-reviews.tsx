// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { MessageSquare, RefreshCw } from "lucide-react";
import { approvalCheck } from "@/lib/preview-check";
import { CopyReviewLink } from "./review-link";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import type { Directory } from "./cloud-teams";
import { MigrationReceipt, type Receipt } from "./migration-receipt";
import type { Preview } from "./cloud-previews";

export type Review = {
  receipt?: Receipt | null;
  id: string;
  member: string;
  preview: string;
  name: string;
  team: string;
  reviewer: string;
  revision: number;
  expires: number;
  decision: "approved" | "changes" | null;
  note: string;
  reviewed: number | null;
};
const label = (value: Review["decision"]) =>
  value === "approved"
    ? "Approved"
    : value === "changes"
      ? "Changes requested"
      : "Awaiting review";
async function send(owner: string, body?: object) {
  const res = await fetch("/api/free/teams", {
    method: body ? "POST" : "GET",
    cache: "no-store",
    headers: { "content-type": "application/json", "x-workspace-owner": owner },
    body: body ? JSON.stringify(body) : undefined,
  });
  if (!res.ok)
    throw Error(
      res.status === 429
        ? "Wait a minute before retrying."
        : res.status === 403
          ? "Check your password. GitHub users can set one in Account security."
          : "Review unavailable. Check the revision and team membership.",
    );
  return res;
}
export function ReviewAccess({
  owner,
  preview,
}: {
  owner: string;
  preview: Preview;
}) {
  const [data, set] = useState<Directory>();
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");
  async function sync(body?: object) {
    if (busy) return;
    lock(true);
    fail("");
    try {
      if (body) {
        await send(owner, body);
        set(undefined);
      }
      set(await (await send(owner)).json());
    } catch (e) {
      fail(e instanceof Error ? e.message : "Refresh to check access.");
    } finally {
      lock(false);
    }
  }
  const reviews =
    data?.reviews.filter(
      (r) => r.preview === preview.id && r.revision === preview.revision,
    ) ?? [];
  const check = approvalCheck(preview, reviews);
  const members =
    data?.members.filter(
      (m) =>
        m.manager &&
        m.accepted &&
        !reviews.some((r) => r.reviewer === m.recipient),
    ) ?? [];
  return (
    <div className="grid gap-2 border-t pt-2 text-sm min-w-0">
      <div className="flex gap-2">
        <Button
          variant="ghost"
          size="sm"
          disabled={busy}
          aria-expanded={!!data}
          onClick={() => (data ? set(undefined) : void sync())}
        >
          <MessageSquare />
          Team reviews
        </Button>
        {data && (
          <Button
            size="icon"
            variant="ghost"
            aria-label="Refresh reviews"
            disabled={busy}
            onClick={() => void sync()}
          >
            <RefreshCw />
          </Button>
        )}
      </div>
      {error && (
        <p role="alert" className="text-destructive">
          {error}
        </p>
      )}
      {data && (
        <>
          <p>
            Reviewers can query every branch of revision {preview.revision}.
            They can copy results. Saving any change ends all reviews and
            removes feedback.
          </p>
          {check && (
            <div className="grid gap-2 min-w-0 rounded-lg border bg-slate-50 p-3">
              <strong>Check approved migrations</strong>
              <span>{check.message}</span>
              {check.command && (
                <ApprovedCommand key={check.command} command={check.command} />
              )}
              <a
                className="underline"
                target="_blank"
                rel="noreferrer"
                href="/docs/platform/#check-approved-migrations"
              >
                Set up the GitHub check ↗
              </a>
            </div>
          )}
          {reviews.map((r) => (
            <div
              key={r.id}
              className="grid gap-1 rounded-lg bg-background border p-3 break-all"
            >
              <strong>
                {r.reviewer} · {r.team}
                {r.receipt ? " · Receipt shared" : ""}
              </strong>
              <span>
                {label(r.decision)}
                {r.reviewed
                  ? " · " + new Date(r.reviewed * 1000).toLocaleString()
                  : ""}
              </span>
              <CopyReviewLink review={r} />
              {r.note && <p className="whitespace-pre-wrap">{r.note}</p>}
              <Button
                variant="outline"
                size="sm"
                disabled={busy}
                onClick={() => {
                  if (confirm("End access and remove this review?"))
                    void sync({ action: "end-review", target: r.id });
                }}
              >
                End review
              </Button>
            </div>
          ))}
          {members.length ? (
            <form
              className="grid gap-2 min-w-0"
              onSubmit={(e) => {
                e.preventDefault();
                const form = new FormData(e.currentTarget);
                e.currentTarget.reset();
                void sync({
                  action: "review",
                  shareReceipt: form.has("receipt"),
                  preview: preview.id,
                  revision: preview.revision,
                  target: form.get("member"),
                  password: form.get("password"),
                });
              }}
            >
              <label className="grid gap-1 min-w-0">
                Reviewer
                <select
                  className="border rounded-md bg-background p-2 min-w-0"
                  name="member"
                  aria-label="Reviewer"
                  required
                  defaultValue=""
                >
                  <option value="" disabled>
                    Choose a teammate
                  </option>
                  {members.map((m) => (
                    <option value={m.id} key={m.id}>
                      {m.recipient} · {m.teamName}
                    </option>
                  ))}
                </select>
              </label>
              {preview.receipt && (
                <label className="flex items-start gap-2 text-sm">
                  <input type="checkbox" name="receipt" className="mt-1" />
                  Share the migration receipt, including private repository
                  names, paths, commits and checksums. The reviewer can export
                  it.
                </label>
              )}
              <Input
                type="password"
                name="password"
                required
                autoComplete="current-password"
                aria-label="Review password"
                placeholder="Your PGArbor password"
              />
              <Button type="submit" disabled={busy}>
                Request review
              </Button>
            </form>
          ) : (
            !reviews.length && (
              <small>
                Invite someone in Organizations &amp; teams first. They must
                accept before you can request a review.
              </small>
            )
          )}
        </>
      )}
    </div>
  );
}

export function ReviewDecision({
  owner,
  review,
}: {
  owner: string;
  review: Review;
}) {
  const [note, edit] = useState(review.note);
  const [decision, set] = useState(review.decision);
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");
  async function submit(value: Review["decision"]) {
    if (busy) return;
    lock(true);
    fail("");
    try {
      await send(owner, {
        action: "decision",
        target: review.id,
        decision: value,
        note,
      });
      set(value);
    } catch (e) {
      fail(
        e instanceof Error
          ? e.message
          : "Could not confirm review. Reopen your team.",
      );
    } finally {
      lock(false);
    }
  }
  return (
    <section className="grid gap-3 rounded-xl border bg-white p-4 text-sm">
      <strong role="status">
        Revision {review.revision} · {label(decision)}
      </strong>
      {review.receipt && <MigrationReceipt receipt={review.receipt} />}
      <label className="grid gap-1">
        Feedback for the owner
        <textarea
          className="border rounded-lg p-2"
          maxLength={500}
          value={note}
          disabled={busy}
          placeholder="Keep secrets and query results out of feedback."
          onChange={(e) => edit(e.target.value)}
        />
      </label>
      <small>
        This decision covers the whole preview. The owner can see your note
        until this review ends.
      </small>
      <div className="flex flex-wrap gap-2">
        <Button disabled={busy} onClick={() => void submit("approved")}>
          Approve revision
        </Button>
        <Button
          variant="outline"
          disabled={busy || !note.trim()}
          onClick={() => void submit("changes")}
        >
          Request changes
        </Button>
      </div>
      {error && (
        <p role="alert" className="text-destructive">
          {error}
        </p>
      )}
    </section>
  );
}

function ApprovedCommand({ command }: { command: string }) {
  const [label, set] = useState("Copy approval check");
  return (
    <>
      <code className="break-all text-xs">{command}</code>
      <Button
        size="sm"
        variant="outline"
        onClick={async () => {
          try {
            await navigator.clipboard.writeText(command);
            set("Command copied");
          } catch {
            set("Select the command above");
          }
        }}
      >
        {label}
      </Button>
    </>
  );
}
