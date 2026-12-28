// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import CloudBackup from "./cloud-backup";
export default function Recovery() {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [session, reset] = useState(0);
  return (
    <section className="min-w-0">
      <CloudBackup
        key={session}
        source={null}
        disabled={busy}
        perform={async (action) => {
          setBusy(true);
          setError("");
          try {
            await action();
          } catch (e) {
            setError(
              e instanceof Error ? e.message : "Could not check this backup.",
            );
          } finally {
            setBusy(false);
          }
        }}
      />
      {error && (
        <p role="alert" className="my-2 text-sm text-destructive">
          {error}
        </p>
      )}
      <button
        type="button"
        className="mt-3 text-xs underline"
        disabled={busy}
        onClick={() => {
          setError("");
          reset(session + 1);
        }}
      >
        Clear backup and results
      </button>
    </section>
  );
}
