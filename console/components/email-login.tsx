// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Mail } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

type Operation = {
  busy: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
};
export async function mailAction(body: object, owner?: string) {
  const res = await fetch(
    owner ? "/api/free/security/email" : "/api/free/login/email",
    {
      method: "POST",
      headers: {
        "content-type": "application/json",
        ...(owner ? { "x-workspace-owner": owner } : {}),
      },
      body: JSON.stringify(body),
      redirect: "error",
    },
  );
  if (res.status === 429)
    throw Error("Too many attempts. Wait a minute and try again.");
  if (!res.ok)
    throw Error(
      "Email sign-in failed. Check your details or request a new link in this browser.",
    );
}
export function RequestEmail({ busy, perform }: Operation) {
  const [sent, show] = useState(false);
  return (
    <details className="rounded-lg border p-3">
      <summary className="font-medium">
        <Mail className="inline size-4 mr-1" />
        Sign in with a magic link
      </summary>
      <form
        className="mt-3 grid gap-3"
        onSubmit={(e) => {
          e.preventDefault();
          const email = new FormData(e.currentTarget).get("email");
          show(false);
          void perform(async () => {
            await mailAction({ action: "request", email });
            show(true);
          });
        }}
      >
        <small>
          Use the address you verified in Account security. This won’t create a
          new account.
        </small>
        <label>
          Sign-in email
          <Input
            type="email"
            autoComplete="email"
            name="email"
            required
            maxLength={254}
          />
        </label>
        <Button type="submit" variant="outline" disabled={busy}>
          Email a sign-in link
        </Button>
        {sent && (
          <p role="status">
            If the address is linked, open the email in this browser within ten
            minutes. Wait a minute before requesting another.
          </p>
        )}
      </form>
    </details>
  );
}

export function LoginAddress({
  owner,
  address,
  busy,
  perform,
  refresh,
}: Operation & {
  owner: string;
  address: string | null;
  refresh: () => Promise<void>;
}) {
  const [message, show] = useState("");
  return (
    <form
      className="grid gap-3 border-t pt-3"
      onSubmit={(e) => {
        e.preventDefault();
        const form = e.currentTarget;
        const data = new FormData(form);
        if (
          address &&
          !confirm("Remove email sign-in and cancel any outstanding link?")
        )
          return;
        show("");
        void perform(async () => {
          await mailAction(
            {
              action: address ? "remove" : "enroll",
              email: data.get("email"),
              password: data.get("password"),
            },
            owner,
          );
          form.reset();
          show(
            address
              ? "Email sign-in removed."
              : "Open the confirmation email in this browser within ten minutes. This address becomes a sign-in method only after you confirm.",
          );
          await refresh();
        });
      }}
    >
      <h2>Email sign-in</h2>
      {address ? (
        <p className="break-all">Verified · {address}</p>
      ) : (
        <>
          <small>
            Confirm a private mailbox to sign in with a one-time link. Keep your
            password for security settings and integrations.
          </small>
          <label>
            Sign-in email
            <Input
              type="email"
              autoComplete="email"
              name="email"
              required
              maxLength={254}
            />
          </label>
        </>
      )}
      <label>
        Confirm password for email sign-in
        <Input
          name="password"
          type="password"
          required
          maxLength={128}
          autoComplete="current-password"
        />
      </label>
      <Button type="submit" disabled={busy} variant="outline">
        {address ? "Remove email sign-in" : "Send confirmation email"}
      </Button>
      {message && <p role="status">{message}</p>}
    </form>
  );
}
