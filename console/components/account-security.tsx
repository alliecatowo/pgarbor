// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { ShieldCheck, Fingerprint } from "lucide-react";
import { Button } from "./ui/button";
import SecurityHistory from "./security-history";
import { RecoverySettings } from "./account-recovery";
import { LoginAddress } from "./email-login";
import { LoginMethods } from "./github-login";
import { Input } from "./ui/input";

type Security = {
  email?: { address: string | null };
  password: boolean;
  recoveryExpires: number | null;
  github: boolean;
  linked: boolean;
  sessions: {
    id: string;
    device: string;
    current: boolean;
    createdAt: string;
    expiresAt: string;
  }[];
  passkeys: { id: string; name: string | null; createdAt: string | null }[];
};

export function AccountSecurity({
  owner,
  busy,
  perform,
  add,
}: {
  owner: string;
  busy: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
  add: () => Promise<void>;
}) {
  const [passwordVersion, rotate] = useState(0);
  const [info, setInfo] = useState<Security | null>(null);
  const [message, setMessage] = useState("");
  const headers = {
    "x-workspace-owner": owner,
    "content-type": "application/json",
  };
  async function refresh() {
    const res = await fetch("/api/free/security", {
      headers,
      cache: "no-store",
    });
    if (!res.ok)
      throw Error(
        "Could not load account security. Refresh and sign in again.",
      );
    setInfo(await res.json());
  }
  function update(action: () => Promise<void>, success: string) {
    void perform(async () => {
      setMessage("");
      await action();
      setMessage(success);
      await refresh();
    });
  }
  async function post(path: string, body: object = {}) {
    const res = await fetch("/api/free/" + path, {
      method: "POST",
      headers,
      body: JSON.stringify(body),
    });
    if (path === "security/session" && res.status === 404) {
      await refresh();
      throw Error(
        "That session is no longer active. The list has been refreshed.",
      );
    }
    if (res.status === 429)
      throw Error("Too many attempts. Wait a minute and retry.");
    if (!res.ok)
      throw Error(
        path === "change-password" && res.status === 400
          ? "Check your current password and choose a different new one."
          : "Could not update your account. Refresh and sign in again.",
      );
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={busy}
        aria-expanded={!!info}
        onClick={() => {
          setMessage("");
          if (info) setInfo(null);
          else void perform(refresh);
        }}
      >
        <ShieldCheck />
        Account security
      </Button>
      {info && (
        <section className="grid gap-4 text-sm" aria-label="Account security">
          {message && (
            <p role="status" className="text-emerald-800">
              {message}
            </p>
          )}
          <SecurityHistory owner={owner} disabled={busy} />
          <div className="grid gap-2">
            <h2 className="font-semibold">Passkeys</h2>
            {info.passkeys.map((key, i) => (
              <div
                className="flex items-center justify-between gap-2"
                key={key.id}
              >
                <div className="min-w-0 break-all">
                  {key.name || "Passkey " + (i + 1)}
                  {key.createdAt && (
                    <div className="text-xs text-muted-foreground">
                      Added {new Date(key.createdAt).toLocaleString()}
                    </div>
                  )}
                </div>
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() => {
                    if (
                      confirm(
                        "Remove this passkey? Make sure you have another way to sign in.",
                      )
                    )
                      update(
                        () => post("passkey/delete-passkey", { id: key.id }),
                        "Passkey removed",
                      );
                  }}
                >
                  Remove
                </Button>
              </div>
            ))}
            <Button
              variant="outline"
              disabled={busy}
              onClick={() => update(add, "Passkey added")}
            >
              <Fingerprint />
              Add a passkey
            </Button>
          </div>
          <div className="grid gap-2 border-t pt-3">
            <h2 className="font-semibold">
              Active sessions ({info.sessions.length})
            </h2>
            <p className="text-xs text-muted-foreground">
              Browser names are estimates. Check when each session started.
            </p>
            <ul className="grid gap-2 max-h-72 overflow-auto">
              {info.sessions.map((s) => (
                <li key={s.id} className="rounded-lg border p-3 grid gap-1">
                  <div className="font-medium">
                    {s.device}
                    {s.current && (
                      <span className="ml-2 text-xs text-muted-foreground">
                        This session
                      </span>
                    )}
                  </div>
                  <div className="text-xs text-muted-foreground">
                    Started {new Date(s.createdAt).toLocaleString()}
                  </div>
                  <div className="text-xs text-muted-foreground">
                    Expires {new Date(s.expiresAt).toLocaleString()}
                  </div>
                  {!s.current && (
                    <Button
                      className="mt-1 justify-self-start"
                      size="sm"
                      variant="outline"
                      disabled={busy}
                      aria-label={
                        "Sign out " +
                        s.device +
                        " started " +
                        new Date(s.createdAt).toLocaleString()
                      }
                      onClick={() => {
                        if (
                          confirm(
                            "Sign out " +
                              s.device +
                              " started " +
                              new Date(s.createdAt).toLocaleString() +
                              "? Unsaved work on that device could be lost.",
                          )
                        )
                          update(
                            () => post("security/session", { id: s.id }),
                            "Session signed out",
                          );
                      }}
                    >
                      Sign out device
                    </Button>
                  )}
                </li>
              ))}
            </ul>
            <Button
              variant="outline"
              disabled={busy}
              onClick={() => {
                setMessage("");
                void perform(refresh);
              }}
            >
              Refresh sessions
            </Button>
            <Button
              variant="outline"
              disabled={busy || !info.sessions.some((s) => !s.current)}
              onClick={() =>
                update(
                  () => post("revoke-other-sessions"),
                  "Other sessions signed out",
                )
              }
            >
              Sign out other sessions
            </Button>
          </div>
          {info.password && (
            <RecoverySettings
              key={passwordVersion}
              owner={owner}
              expires={info.recoveryExpires}
              busy={busy}
              perform={perform}
              refresh={refresh}
            />
          )}
          {info.email && info.password && (
            <LoginAddress
              owner={owner}
              address={info.email.address}
              busy={busy}
              perform={perform}
              refresh={refresh}
            />
          )}
          <LoginMethods
            owner={owner}
            linked={info.linked}
            enabled={info.github}
            hasPassword={info.password}
            busy={busy}
            update={update}
          />
          {info.password && (
            <form
              className="grid gap-3 border-t pt-3"
              onSubmit={(event) => {
                event.preventDefault();
                const form = event.currentTarget;
                const data = new FormData(form);
                update(async () => {
                  await post("change-password", Object.fromEntries(data));
                  rotate((v) => v + 1);
                  form.reset();
                }, "Password changed. Other sessions signed out.");
              }}
            >
              <label>
                Current password
                <Input
                  required
                  type="password"
                  name="currentPassword"
                  autoComplete="current-password"
                  maxLength={128}
                />
              </label>
              <label>
                New password
                <Input
                  required
                  type="password"
                  name="newPassword"
                  autoComplete="new-password"
                  minLength={15}
                  maxLength={128}
                />
              </label>
              <small>
                Use at least 15 characters. Changing your password signs out all
                other sessions and invalidates your recovery code.
              </small>
              <Button disabled={busy} type="submit">
                Change password
              </Button>
            </form>
          )}
        </section>
      )}
    </>
  );
}
