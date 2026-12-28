// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useState } from "react";
import { mailAction } from "@/components/email-login";
import { Button } from "@/components/ui/button";

export default function MailConfirmation() {
  const [link, set] = useState<{ kind: string; token: string }>();
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");
  useEffect(() => {
    const match = /^#(login|enroll)=([0-9a-f]{64})$/.exec(location.hash);
    history.replaceState(history.state, "", location.pathname);
    if (match) queueMicrotask(() => set({ kind: match[1], token: match[2] }));
  }, []);
  const enroll = link?.kind === "enroll";
  async function submit() {
    if (!link || busy) return;
    lock(true);
    try {
      if (enroll) {
        const res = await fetch("/api/free/me", { cache: "no-store" });
        if (!res.ok) throw Error();
        const { owner } = await res.json();
        if (!owner) throw Error();
        await mailAction({ action: "confirm", token: link.token }, owner);
      } else await mailAction({ action: "redeem", token: link.token });
      if (enroll) {
        set(undefined);
        fail("Sign-in address confirmed. You can now use a magic link.");
        lock(false);
      } else location.replace("/console");
    } catch {
      fail(
        "This link could not be used. Return to the browser where you requested it and ask for a new link.",
      );
      set(undefined);
      lock(false);
    }
  }
  return (
    <main className="free-page">
      <section className="free-card">
        <strong>PGArbor</strong>
        {link ? (
          <>
            <h1>{enroll ? "Enable email sign-in" : "Sign in to PGArbor"}</h1>
            <p>
              {enroll
                ? "Confirm only if you added this mailbox in Account security. Anyone with access to this mailbox will be able to request sign-in links."
                : "Continue only if you requested a sign-in link on this device."}
            </p>
            <Button disabled={busy} onClick={() => void submit()}>
              {enroll ? "Confirm sign-in address" : "Continue to console"}
            </Button>
          </>
        ) : (
          <p role="status">
            {error || "Open the complete link from your email."}
          </p>
        )}
        <a href="/console" className="underline">
          Return to console
        </a>
      </section>
    </main>
  );
}
