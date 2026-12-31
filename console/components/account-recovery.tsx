// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

type Props = {
  busy: boolean;
  perform: (fn: () => Promise<void>) => Promise<void>;
};

export function RecoverySettings({
  owner,
  expires,
  busy,
  perform,
  refresh,
}: Props & {
  owner: string;
  expires: number | null;
  refresh: () => Promise<void>;
}) {
  const [code, setCode] = useState("");
  const [status, setStatus] = useState("");
  return (
    <section
      aria-label="Password recovery"
      className="grid min-w-0 gap-2 border-t pt-3"
    >
      <h2
        id="password-recovery"
        tabIndex={-1}
        className="font-semibold scroll-mt-24"
      >
        Password recovery
      </h2>
      <p>
        {expires
          ? "Code expires " +
            new Date(expires * 1000).toLocaleDateString() +
            "."
          : "No active code."}{" "}
        Save a single-use code away from your password. It expires after 180
        days. Anyone with the code and your username can reset your password.
      </p>
      {status && <p role="status">{status}</p>}
      {code ? (
        <div className="grid min-w-0 gap-2 rounded-lg bg-muted p-3">
          <label htmlFor="saved-recovery-code">Recovery code</label>
          <textarea
            id="saved-recovery-code"
            className="block w-full resize-none break-all rounded border bg-white p-2 font-mono text-xs"
            rows={4}
            readOnly
            value={code}
            onFocus={(e) => e.target.select()}
          />
          <p>Save this now. You won’t see it again.</p>
          <Button variant="outline" onClick={() => setCode("")}>
            I saved my code
          </Button>
        </div>
      ) : (
        <form
          className="grid gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            const form = e.currentTarget;
            const action = (
              e.nativeEvent as SubmitEvent
            ).submitter?.getAttribute("value");
            if (!action) return;
            if (
              expires &&
              !confirm(
                action === "revoke"
                  ? "Revoke your recovery code?"
                  : "Replace your recovery code? Your previous code will stop working.",
              )
            )
              return;
            const password = new FormData(form).get("password");
            form.reset();
            void perform(async () => {
              setStatus("");
              const res = await fetch("/api/free/security/recovery", {
                method: "POST",
                headers: {
                  "content-type": "application/json",
                  "x-workspace-owner": owner,
                },
                body: JSON.stringify({ password, action }),
              });
              if (!res.ok)
                throw Error(
                  res.status === 429
                    ? "Wait a minute before trying again."
                    : "Check your password and refresh Account security.",
                );
              if (action === "create") setCode((await res.json()).code);
              else setStatus("Recovery code revoked.");
              await refresh();
            });
          }}
        >
          <label>
            Confirm password for recovery
            <Input
              required
              type="password"
              name="password"
              autoComplete="current-password"
              maxLength={128}
            />
          </label>
          <div className="flex flex-wrap gap-2">
            <Button
              type="submit"
              value="create"
              variant="outline"
              disabled={busy}
            >
              {expires ? "Replace recovery code" : "Create recovery code"}
            </Button>
            {expires && (
              <Button
                type="submit"
                variant="outline"
                value="revoke"
                disabled={busy}
              >
                Revoke code
              </Button>
            )}
          </div>
        </form>
      )}
    </section>
  );
}

export function RecoverPassword({
  busy,
  perform,
  finish,
}: Props & { finish: (done: boolean) => void }) {
  return (
    <form
      aria-label="Reset password"
      className="grid gap-3 rounded-lg bg-muted p-4 text-sm"
      onSubmit={(e) => {
        e.preventDefault();
        const form = e.currentTarget;
        const data = new FormData(form);
        if (data.get("newPassword") !== data.get("repeat")) {
          void perform(async () => {
            throw Error("New passwords do not match.");
          });
          return;
        }
        void perform(async () => {
          const res = await fetch("/api/free/recover", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({
              username: String(data.get("username")).trim().toLowerCase(),
              code: String(data.get("code")).trim(),
              newPassword: data.get("newPassword"),
            }),
          });
          if (!res.ok)
            throw Error(
              res.status === 429
                ? "Wait a minute before trying again."
                : res.status === 409
                  ? "Sign out before using a recovery code."
                  : "Check your username and recovery code. Codes expire after 180 days and work once.",
            );
          form.reset();
          finish(true);
        });
      }}
    >
      <p>
        Use the code you saved in Account security. Resetting signs out all
        sessions. Existing passkeys, linked accounts and app tokens stay active.
      </p>
      <label>
        Account username
        <Input
          name="username"
          required
          autoComplete="username"
          maxLength={32}
        />
      </label>
      <label>
        Recovery code
        <Input
          type="password"
          autoComplete="off"
          name="code"
          required
          maxLength={80}
        />
      </label>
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
      <label>
        Repeat new password
        <Input
          required
          name="repeat"
          type="password"
          minLength={15}
          maxLength={128}
          autoComplete="new-password"
        />
      </label>
      <small>
        Use 15–128 characters. Without a saved code, try a linked sign-in method
        to download your data.
      </small>
      <Button disabled={busy} type="submit">
        Reset password
      </Button>
      <Button
        type="button"
        variant="outline"
        disabled={busy}
        onClick={() => finish(false)}
      >
        Back to sign in
      </Button>
    </form>
  );
}
