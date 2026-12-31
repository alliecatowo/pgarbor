// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
export async function githubLogin(
  action: "signup" | "signin" | "link" | "unlink",
  owner = "",
  password?: FormDataEntryValue | null,
) {
  const res = await fetch("/api/free/login/github", {
    method: "POST",
    headers: { "content-type": "application/json", "x-workspace-owner": owner },
    body: JSON.stringify({ action, password }),
  });
  if (!res.ok)
    throw Error(
      res.status === 429
        ? "Wait a minute before retrying."
        : owner
          ? "Check your password and sign in again before changing GitHub access."
          : "Could not start GitHub sign-in.",
    );
  if (action === "unlink") return;
  const url = new URL((await res.json()).url);
  if (
    url.origin !== "https://github.com" ||
    url.pathname !== "/login/oauth/authorize"
  )
    throw Error("Invalid authorization destination.");
  location.assign(url.href);
}
export function LoginMethods({
  owner,
  linked,
  enabled,
  hasPassword,
  busy,
  update,
}: {
  owner: string;
  linked: boolean;
  enabled: boolean;
  hasPassword: boolean;
  busy: boolean;
  update: (action: () => Promise<void>, message: string) => void;
}) {
  const [changing, change] = useState(false);
  if (!hasPassword)
    return (
      <form
        className="grid gap-3 border-t pt-3"
        onSubmit={(event) => {
          event.preventDefault();
          const newPassword = new FormData(event.currentTarget).get(
            "newPassword",
          );
          update(async () => {
            const res = await fetch("/api/free/initial-password", {
              method: "POST",
              headers: {
                "content-type": "application/json",
                "x-workspace-owner": owner,
              },
              body: JSON.stringify({ newPassword }),
            });
            if (!res.ok)
              throw Error(
                "Sign in again and set a password within ten minutes.",
              );
          }, "Password saved. You can now sign in with your PGArbor username.");
        }}
      >
        <h2
          id="initial-password"
          tabIndex={-1}
          className="font-semibold scroll-mt-24"
        >
          Add a password
        </h2>
        <small>
          Set a password of at least 15 characters for account recovery,
          workflow connections and account deletion.
        </small>
        <label>
          New password
          <Input
            required
            name="newPassword"
            type="password"
            minLength={15}
            maxLength={128}
            autoComplete="new-password"
          />
        </label>
        <Button type="submit" disabled={busy}>
          Set password
        </Button>
      </form>
    );
  if (!enabled) return null;
  return (
    <div className="grid gap-2 border-t pt-3">
      <h2 className="font-semibold">GitHub sign-in</h2>
      <p className="text-muted-foreground">
        {linked
          ? "Your GitHub account can sign in to this project."
          : "Add GitHub as another way to sign in to this account."}
      </p>
      <Button
        disabled={busy}
        variant="outline"
        onClick={() => change(!changing)}
      >
        {changing ? "Cancel" : linked ? "Unlink GitHub" : "Link GitHub"}
      </Button>
      {changing && (
        <form
          className="grid gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            const password = new FormData(event.currentTarget).get("password");
            event.currentTarget.reset();
            update(
              async () => {
                await githubLogin(linked ? "unlink" : "link", owner, password);
                change(false);
              },
              linked
                ? "GitHub removed. Existing sessions remain active."
                : "Continuing to GitHub…",
            );
          }}
        >
          <label>
            PGArbor password
            <Input
              required
              name="password"
              type="password"
              autoComplete="current-password"
            />
          </label>
          <Button type="submit" disabled={busy}>
            {linked ? "Confirm unlink" : "Continue to GitHub"}
          </Button>
        </form>
      )}
    </div>
  );
}
