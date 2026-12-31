// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

type Review = {
  guard: string;
  project: { name: string; revision: number } | null;
  history: number;
  checkpoint: boolean;
  previews: number;
  queries: number;
  organization: string | null;
  teams: number;
  members: number;
  profiles: number;
  memberships: number;
};

export function AccountRemoval({
  owner,
  username,
  busy,
  perform,
  deleted,
}: {
  owner: string;
  username: string;
  busy: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
  deleted: () => void;
}) {
  const [review, setReview] = useState<Review | null>(null);
  const [error, fail] = useState("");
  const headers = { "x-workspace-owner": owner };
  function load() {
    void perform(async () => {
      setReview(null);
      fail("");
      try {
        const res = await fetch("/api/free/security/removal", {
          headers,
          cache: "no-store",
        });
        if (!res.ok)
          return fail(
            "Check your sign-in and refresh Projects before reviewing deletion.",
          );
        setReview(await res.json());
      } catch {
        fail("Could not load the deletion review. Try again.");
      }
    });
  }
  return (
    <details
      className="w-full min-w-0 border-t pt-3 text-sm"
      onToggle={(event) => {
        if (!event.currentTarget.open) {
          setReview(null);
          fail("");
        }
      }}
    >
      <summary className="cursor-pointer font-medium">Delete account</summary>
      <div className="mt-3 grid min-w-0 gap-3 text-foreground">
        <p>
          Review what will be permanently removed. Back up your database first
          and notify anyone who depends on it.
        </p>
        <Button
          className="w-fit"
          variant="outline"
          disabled={busy}
          onClick={load}
        >
          {review ? "Refresh deletion review" : "Review deletion"}
        </Button>
        {error && (
          <p role="alert" className="text-red-800">
            {error}
          </p>
        )}
        {review && (
          <form
            key={review.guard}
            className="grid min-w-0 gap-3"
            onSubmit={(event) => {
              event.preventDefault();
              const password = new FormData(event.currentTarget).get(
                "password",
              );
              if (
                !confirm(
                  "Permanently delete " +
                    username +
                    " and everything listed in this review? This cannot be undone.",
                )
              )
                return;
              event.currentTarget.reset();
              void perform(async () => {
                fail("");
                try {
                  const res = await fetch("/api/free/delete-user", {
                    method: "POST",
                    headers: { ...headers, "content-type": "application/json" },
                    body: JSON.stringify({ password, guard: review.guard }),
                  });
                  if (res.ok) {
                    deleted();
                    return;
                  }
                  if (res.status === 403)
                    return fail("Check your PGArbor password and try again.");
                  if (res.status === 429)
                    return fail(
                      "Too many attempts. Wait a minute before trying again.",
                    );
                  setReview(null);
                  if (res.status === 409)
                    return fail(
                      "The account or its resources changed. Refresh Projects and review deletion again.",
                    );
                  fail(
                    "Could not confirm deletion. Refresh Projects and check your sign-in.",
                  );
                } catch {
                  setReview(null);
                  fail(
                    "Connection interrupted. Check your account before trying again.",
                  );
                }
              });
            }}
          >
            <section
              aria-label="Deletion impact"
              className="grid min-w-0 gap-3 rounded-lg border border-red-200 bg-red-50 p-3 text-red-950"
            >
              <h3 className="break-all font-semibold">{username}</h3>
              <p>
                All sign-in methods, sessions, security history, usage and team
                memberships will be removed.
              </p>
              <dl className="grid gap-2">
                {(
                  [
                    [
                      "Cloud project",
                      review.project
                        ? review.project.name +
                          " · revision " +
                          review.project.revision
                        : "None",
                    ],
                    ["Earlier saves", review.history],
                    ["Protected checkpoint", review.checkpoint ? "Yes" : "No"],
                    ["Stored previews", review.previews],
                    ["Saved queries", review.queries],
                    ["Organization you own", review.organization ?? "None"],
                    ["Teams in this organization", review.teams],
                    [
                      "Team memberships and invitations in this organization",
                      review.members,
                    ],
                    ["Work profiles in this organization", review.profiles],
                    ["Your memberships and invitations", review.memberships],
                  ] as const
                ).map(([label, value]) => (
                  <div
                    key={label}
                    className="flex min-w-0 justify-between gap-3 border-t border-red-200 pt-2"
                  >
                    <dt>{label}</dt>
                    <dd className="max-w-[55%] break-words text-right font-medium">
                      {value}
                    </dd>
                  </div>
                ))}
              </dl>
              {review.queries > 0 && (
                <p>
                  Database backups exclude saved SQL.{" "}
                  <a
                    className="underline"
                    href="/docs/platform/#back-up-and-restore-saved-queries"
                    target="_blank"
                    rel="noopener noreferrer"
                  >
                    Back up saved queries separately ↗
                  </a>
                </p>
              )}
              {review.project && (
                <p>
                  This includes all branches, snapshots, activity and project
                  grants. Downloaded copies remain with their holders.
                </p>
              )}
              {review.organization && (
                <p>
                  Everyone in this organization loses access. Their separate
                  personal accounts remain.
                </p>
              )}
            </section>
            <label>
              Confirm password for deletion
              <Input
                required
                type="password"
                autoComplete="current-password"
                name="password"
                maxLength={128}
              />
            </label>
            <Button variant="destructive" type="submit" disabled={busy}>
              Delete account permanently
            </Button>
          </form>
        )}
      </div>
    </details>
  );
}
