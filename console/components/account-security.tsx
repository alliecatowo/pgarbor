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
  add: (name?: string) => Promise<void>;
}) {
  const [label, setLabel] = useState("");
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
          <section
            aria-label="Sign-in and recovery"
            className="grid gap-3 rounded-xl border bg-emerald-50/50 p-3"
          >
            <h2 className="font-semibold">Sign-in and recovery</h2>
            <dl className="grid gap-2 text-xs">
              {[
                ["Password", info.password ? "Set" : "Not set"],
                ["Passkeys", String(info.passkeys.length) + " registered"],
                [
                  "GitHub",
                  info.linked
                    ? info.github
                      ? "Linked"
                      : "Linked · unavailable"
                    : "Not linked",
                ],
                ...(info.email
                  ? [
                      [
                        "Email address",
                        info.email.address ? "Verified" : "Not verified",
                      ],
                    ]
                  : []),
                [
                  "Recovery code",
                  info.recoveryExpires
                    ? "Expires " +
                      new Date(info.recoveryExpires * 1000).toLocaleDateString()
                    : "None",
                ],
              ].map(([title, detail]) => (
                <div
                  key={title}
                  className="flex flex-wrap justify-between gap-1"
                >
                  <dt>{title}</dt>
                  <dd className="font-medium">{detail}</dd>
                </div>
              ))}
            </dl>
            <p className="text-xs">
              {!info.password
                ? "Set a password within ten minutes of signing in to enable password recovery."
                : !info.recoveryExpires
                  ? "Save a one-time code while you know your password. A passkey can sign you in, but it cannot reset a forgotten password."
                  : "Keep your username and code separate from your password. A password change invalidates the code."}
            </p>
            <div className="flex flex-wrap gap-2">
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() =>
                  document
                    .getElementById(
                      info.password ? "password-recovery" : "initial-password",
                    )
                    ?.focus()
                }
              >
                {info.password ? "Review recovery" : "Go to password setup"}
              </Button>
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() =>
                  document.getElementById("security-sessions")?.focus()
                }
              >
                Review sessions
              </Button>
            </div>
          </section>
          <SecurityHistory owner={owner} disabled={busy} />
          <div className="grid gap-2">
            <h2 className="font-semibold">Passkeys</h2>
            {info.passkeys.map((key, i) => (
              <div
                className="flex items-center justify-between gap-2"
                key={key.id}
              >
                <div className="min-w-0 break-all">
                  <span>{key.name || "Passkey " + (i + 1)}</span>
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
                        "Remove " +
                          (key.name || "Passkey " + (i + 1)) +
                          "? Make sure you have another way to sign in.",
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
            <label className="grid gap-1 text-xs">
              Passkey label (optional)
              <select
                className="w-full rounded-md border bg-background p-2 text-sm"
                value={label}
                disabled={busy}
                onChange={(e) => setLabel(e.target.value)}
              >
                <option value="">Automatic</option>
                {[
                  "Phone",
                  "Tablet",
                  "Laptop",
                  "Desktop",
                  "Password manager",
                  "Security key",
                  "Backup key",
                ].map((name) => (
                  <option key={name}>{name}</option>
                ))}
              </select>
            </label>
            <p className="text-xs text-muted-foreground">
              Choose a label you’ll recognize later. A passkey may sync across
              devices.
            </p>
            <Button
              variant="outline"
              disabled={busy}
              onClick={() =>
                update(async () => {
                  await add(label || undefined);
                  setLabel("");
                }, "Passkey added")
              }
            >
              <Fingerprint />
              Add a passkey
            </Button>
          </div>
          <div className="grid gap-2 border-t pt-3">
            <h2
              id="security-sessions"
              tabIndex={-1}
              className="font-semibold scroll-mt-24"
            >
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
