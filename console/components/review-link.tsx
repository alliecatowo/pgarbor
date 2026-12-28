// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState, useEffect } from "react";
import { Copy, GitPullRequest } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import type { Directory, SharedProject } from "./cloud-teams";
import type { Review } from "./preview-reviews";

const storageKey = "pgarbor.pending-review";
const valid =
  /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

// Only a locator survives a same-tab sign-in redirect. Never store grants,
// usernames, SQL or arbitrary return URLs. Expiry here only limits navigation.
export function reviewTarget(signedIn: boolean) {
  const fragment = location.hash.slice("#review=".length);
  let id =
    location.hash.startsWith("#review=") && valid.test(fragment)
      ? fragment
      : "";
  if (location.search.includes("preview=")) return "";
  try {
    const pending = sessionStorage.getItem(storageKey);
    if (!id && !location.hash && pending) {
      const [value, until] = pending.split("/");
      if (valid.test(value) && Number(until) > Date.now()) id = value;
    }
    if (signedIn || !id) sessionStorage.removeItem(storageKey);
    else if (location.hash)
      sessionStorage.setItem(storageKey, id + "/" + (Date.now() + 600000));
  } catch {
    // Browsers can disable session storage. Reopening the link still works.
  }
  return id;
}

export function CopyReviewLink({ review }: { review: Review }) {
  const [state, set] = useState<"idle" | "copied" | "manual">("idle");
  const link = location.origin + "/console#review=" + review.id;
  return (
    <div className="grid gap-1 min-w-0">
      <Button
        size="sm"
        variant="outline"
        onClick={async () => {
          try {
            await navigator.clipboard.writeText(link);
            set("copied");
          } catch {
            set("manual");
          }
        }}
      >
        <Copy />
        Copy review link
      </Button>
      {state === "manual" && (
        <Input
          readOnly
          aria-label="Private review link"
          value={link}
          onFocus={(e) => e.target.select()}
        />
      )}
      <small aria-live="polite">
        {state === "copied" ? "Copied. " : ""}Only {review.reviewer} can open
        this link.
      </small>
    </div>
  );
}

export function ReviewLanding({
  owner,
  username,
  id,
  enter,
  close,
}: {
  owner: string;
  username: string;
  id: string;
  enter: (access: SharedProject) => Promise<void>;
  close: () => void;
}) {
  const [access, set] = useState<SharedProject>();
  const [error, fail] = useState("");
  const [busy, lock] = useState(false);
  useEffect(() => {
    const controller = new AbortController();
    async function load() {
      const res = await fetch("/api/free/teams", {
        headers: { "x-workspace-owner": owner },
        cache: "no-store",
        signal: controller.signal,
      });
      if (!res.ok) throw Error();
      const data: Directory = await res.json();
      if (controller.signal.aborted) return;
      const review = data.reviews.find((r) => r.id === id);
      const member = data.members.find(
        (m) => !m.manager && m.accepted && m.id === review?.member,
      );
      if (!review || !member) {
        fail(
          "This review ended or belongs to another account. Check your username or ask the owner for a new link.",
        );
        return;
      }
      set({
        id,
        owner: member.owner,
        name: review.name,
        team: member.orgName + " / " + member.teamName,
        revision: review.revision,
        expires: review.expires,
        review,
      });
    }
    load().catch(() => {
      if (!controller.signal.aborted)
        fail("Could not check access. Reload to retry.");
    });
    return () => controller.abort();
  }, [id, owner]);
  return (
    <main className="free-page">
      <section className="free-card">
        <strong className="flex items-center gap-2">
          <GitPullRequest />
          Private preview review
        </strong>
        <p className="break-all text-sm">Signed in as {username}</p>
        {!access && !error && <p role="status">Checking your team access…</p>}
        {access && (
          <>
            <div className="grid gap-2 rounded-lg border bg-slate-50 p-4 break-all">
              <h1>{access.name}</h1>
              <strong>Revision {access.revision}</strong>
              <span>{access.team}</span>
              <span>Owner · {access.owner}</span>
              {access.review?.receipt && (
                <span>Migration receipt included</span>
              )}
              <small>
                Until {new Date(access.expires * 1000).toLocaleString()}
              </small>
            </div>
            <p className="text-sm">
              Opening costs one Cloud SQL request. Runs use your allowance and
              discard writes. The owner sees your username, team, branch and
              activity.
            </p>
            <Button
              disabled={busy}
              onClick={async () => {
                lock(true);
                fail("");
                try {
                  await enter(access);
                } catch (e) {
                  fail(
                    e instanceof Error ? e.message : "Could not open review.",
                  );
                  lock(false);
                }
              }}
            >
              Review preview
            </Button>
          </>
        )}
        {error && <p role="alert">{error}</p>}
        <Button disabled={busy} variant="outline" onClick={close}>
          Back to projects
        </Button>
      </section>
    </main>
  );
}
