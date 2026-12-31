// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { changes, readBaseline, type Report } from "@/lib/access-diff";
import { Button } from "./ui/button";

export function AccessComparison({ report }: { report: Report }) {
  const [before, setBefore] = useState<Report>();
  const [legacy, confirmLegacy] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, fail] = useState(false);
  async function load(file: File) {
    setBusy(true);
    fail(false);
    setBefore(undefined);
    confirmLegacy(false);
    try {
      if (file.size > 524288) throw Error();
      const raw = new TextDecoder("utf-8", { fatal: true }).decode(
        await file.arrayBuffer(),
      );
      setBefore(readBaseline(raw, report));
    } catch {
      fail(true);
    } finally {
      setBusy(false);
    }
  }
  const diff =
    before && (before.accountTag || legacy) ? changes(before, report) : null;
  return (
    <details className="rounded-xl border p-3 text-sm min-w-0">
      <summary className="cursor-pointer font-medium">
        Compare with an earlier review
      </summary>
      <div className="mt-3 grid min-w-0 gap-3 break-words">
        <p>
          Choose a trusted JSON export of this project (up to 512 KiB).
          Comparison runs in this tab and covers all entries. Refreshing clears
          it.
        </p>
        <label className="grid gap-1 min-w-0">
          Earlier access review
          <input
            type="file"
            accept=".json,application/json"
            disabled={busy}
            className="w-full min-w-0 file:rounded-md file:border file:p-2 file:mr-2"
            onChange={(e) => {
              const file = e.currentTarget.files?.[0];
              e.currentTarget.value = "";
              if (file) void load(file);
            }}
          />
        </label>
        {error && (
          <p role="alert">
            Choose a valid review from the same account and project name, no
            newer than this snapshot. Refresh to check the current revision.
          </p>
        )}
        {before && (
          <>
            <div>
              Earlier review · r{before.revision} ·{" "}
              {new Date(before.captured * 1000).toLocaleString()}
            </div>
            {!before.accountTag && (
              <label className="flex gap-2 items-start">
                <input
                  type="checkbox"
                  checked={legacy}
                  onChange={(e) => confirmLegacy(e.target.checked)}
                />
                This older file has no account fingerprint. I checked that it
                belongs to this account.
              </label>
            )}
            {diff && (
              <>
                <p aria-live="polite" className="font-medium">
                  {diff.added.length} new · {diff.removed.length} no longer
                  listed · {diff.policies.length} policy changes
                </p>
                <p className="text-xs text-muted-foreground">
                  Changed entries appear on both sides. Expiry, scope and pauses
                  count. Matching labels can hide replacements. These files are
                  unsigned. Check security history before drawing conclusions.
                </p>
                {diff.policies.length > 0 && (
                  <ul aria-label="Policy changes" className="grid gap-1">
                    {diff.policies.map((p, i) => (
                      <li key={i}>{p}</li>
                    ))}
                  </ul>
                )}
                {(
                  [
                    ["New entries", diff.added],
                    ["No longer listed", diff.removed],
                  ] as const
                ).map(
                  ([label, rows]) =>
                    rows.length > 0 && (
                      <div key={label}>
                        <strong>{label}</strong>
                        <ul
                          aria-label={label}
                          className="divide-y max-h-64 overflow-auto"
                        >
                          {rows.map((row, i) => (
                            <li key={i} className="grid gap-1 py-2">
                              <span>
                                {row.group} · {row.access}
                                {row.save ? " · Save grant" : ""}
                                {row.paused ? " · Paused" : ""}
                              </span>
                              <bdi>{row.principal}</bdi>
                              <bdi>{row.scope}</bdi>
                              {row.expires !== null && (
                                <small>
                                  Expiry ·{" "}
                                  {new Date(
                                    row.expires * 1000,
                                  ).toLocaleString()}
                                </small>
                              )}
                            </li>
                          ))}
                        </ul>
                      </div>
                    ),
                )}
              </>
            )}
            <Button
              size="sm"
              variant="outline"
              onClick={() => setBefore(undefined)}
            >
              Clear comparison
            </Button>
          </>
        )}
      </div>
    </details>
  );
}
