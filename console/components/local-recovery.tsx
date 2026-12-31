// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import LocalLibrary from "./local-library";
import type { Entry } from "@/lib/query-archive";
import CloudBackup from "./cloud-backup";
export default function Recovery() {
  const [session, reset] = useState(0);
  return <RecoverySession key={session} clear={() => reset((n) => n + 1)} />;
}

// Remount the entire session so an in-flight unlock cannot repopulate a
// cleared editor with a selection from the previous library.
function RecoverySession({ clear }: { clear: () => void }) {
  const [query, choose] = useState<Entry>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  return (
    <section className="min-w-0">
      <LocalLibrary choose={choose} disabled={busy} />
      <CloudBackup
        query={query}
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
        onClick={clear}
      >
        Clear backup and results
      </button>
    </section>
  );
}
