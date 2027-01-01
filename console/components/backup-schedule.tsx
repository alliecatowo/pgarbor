// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import type { Confirmation } from "@/lib/backup-manifest";
import { useState } from "react";
import { Button } from "./ui/button";
import { RepositoryFields, WorkflowSetup } from "./repository-setup";
import { Input } from "./ui/input";

type Schedule = {
  id: string;
  repository: string;
  recipient: string;
  expires: number;
  overdue: number;
  stalled: number;
  confirmed: number | null;
  confirmed_revision: number | null;
  confirmed_run: string | null;
  confirmed_digest: string | null;
  artifact: string | null;
  checked: number;
  attempted: number | null;
  exported: number | null;
  revision: number | null;
  run_id: string | null;
};
const time = (n: number) => new Date(n * 1000).toLocaleString();
export function BackupSchedule({
  owner,
  revision,
  recipient,
  onConfirmation,
  disabled,
  perform,
}: {
  owner: string;
  revision: number;
  recipient: string;
  onConfirmation: (confirmation?: Confirmation) => void;
  disabled: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
}) {
  const [schedule, set] = useState<Schedule | null>();
  const [copied, mark] = useState(false);
  function sync(method = "GET", body?: object) {
    void perform(async () => {
      mark(false);
      onConfirmation();
      const headers = {
        "x-workspace-owner": owner,
        "x-revision": String(revision),
        "content-type": "application/json",
      };
      const path = "/api/free/backups";
      if (body) {
        const result = await fetch(path, {
          method,
          headers,
          body: JSON.stringify(body),
        });
        if (!result.ok)
          throw Error(
            result.status === 409
              ? "Project or schedule changed. Reload Projects."
              : result.status === 429
                ? "Too many attempts. Wait one minute."
                : "Check your password, repository IDs and public age recipient.",
          );
      }
      const res = await fetch(path, { headers, cache: "no-store" });
      if (!res.ok) throw Error("Could not load backup settings.");
      const backup: Schedule | null = (await res.json()).backup;
      set(backup);
      if (backup?.confirmed_digest && backup.confirmed_revision)
        onConfirmation({
          revision: backup.confirmed_revision,
          digest: backup.confirmed_digest,
          checked: backup.checked,
        });
    });
  }
  return (
    <details
      onToggle={(e) => {
        if (e.currentTarget.open) sync();
      }}
    >
      <summary className="cursor-pointer font-medium">
        Daily backups with GitHub
      </summary>
      <div className="grid gap-3 mt-3 min-w-0">
        <p>
          Run at 03:37 UTC and keep seven days of encrypted files in GitHub
          Actions.{" "}
          <a
            className="underline"
            href="/docs/platform/#schedule-daily-backups"
            target="_blank"
            rel="noopener noreferrer"
          >
            Setup guide ↗
          </a>
        </p>
        {schedule === null && (
          <form
            className="grid gap-2"
            onSubmit={(e) => {
              e.preventDefault();
              const form = e.currentTarget;
              const body = Object.fromEntries(new FormData(form));
              form.querySelector<HTMLInputElement>(
                "input[type=password]",
              )!.value = "";
              sync("POST", { ...body, recipient });
            }}
          >
            <p className="text-xs text-muted-foreground">
              Use the public age recipient above. Verify a manual backup first.
              Only encrypted data is delivered. The connection expires after 30
              days.
            </p>
            <RepositoryFields backup />
            <label>
              Confirm backup password
              <Input
                required
                name="password"
                type="password"
                placeholder="PGArbor account password"
                autoComplete="current-password"
              />
            </label>
            <Button type="submit" disabled={disabled || !recipient}>
              Authorize encrypted backups
            </Button>
          </form>
        )}
        {schedule && (
          <>
            <strong className="break-all">{schedule.repository}</strong>
            {schedule.checked >= schedule.expires ? (
              <strong role="alert">
                Access expired. Revoke and reconnect to resume backups.
              </strong>
            ) : (
              <>
                <WorkflowSetup />
                <span>Access ends {time(schedule.expires)}</span>
                {schedule.expires - schedule.checked < 259200 && (
                  <strong role="alert">
                    Renew within three days. Revoke, reconnect and update the
                    repository variable.
                  </strong>
                )}
                {!!schedule.overdue && (
                  <strong role="alert">
                    No upload confirmation in 36 hours. Check the workflow in
                    Actions.
                  </strong>
                )}
              </>
            )}
            {/^[a-z0-9][a-z0-9-]*\/[a-z0-9_.-]+$/i.test(schedule.repository) &&
              /^[a-f0-9-]{36}$/.test(schedule.id) && (
                <details className="min-w-0">
                  <summary className="cursor-pointer">
                    Check backups on your machine
                  </summary>
                  <p className="my-2">
                    Use the current workflow and a trusted checkout. Replace
                    KEY_FILE with your local recovery key path. GitHub CLI needs
                    read access to Actions.
                  </p>
                  <strong>Latest scheduled run</strong>
                  <code className="block select-all break-all rounded-md bg-muted p-2 text-xs">
                    mise run verify-github-backup -- {schedule.repository}{" "}
                    {schedule.id} KEY_FILE
                  </code>
                  {schedule.confirmed_run &&
                    /^[1-9]\d*$/.test(schedule.confirmed_run) &&
                    schedule.confirmed_digest &&
                    /^[a-f0-9]{64}$/.test(schedule.confirmed_digest) &&
                    Number.isSafeInteger(schedule.confirmed_revision) && (
                      <>
                        <strong>Last confirmed upload</strong>
                        <code className="block select-all break-all rounded-md bg-muted p-2 text-xs">
                          mise run verify-github-backup -- {schedule.repository}{" "}
                          {schedule.id} KEY_FILE --run {schedule.confirmed_run}{" "}
                          --revision {schedule.confirmed_revision} --sha256{" "}
                          {schedule.confirmed_digest}
                        </code>
                      </>
                    )}
                  <a
                    href="/docs/platform/#check-the-latest-github-backup"
                    className="underline"
                    target="_blank"
                    rel="noreferrer"
                  >
                    Schedule verification and alerts ↗
                  </a>
                </details>
              )}
            <details>
              <summary>Saved public recipient</summary>
              <code className="break-all text-xs">{schedule.recipient}</code>
            </details>
            {schedule.confirmed && (
              <div className="grid gap-1 rounded-md border p-2">
                <strong>
                  Upload confirmed · Revision {schedule.confirmed_revision}
                </strong>
                <span>{time(schedule.confirmed)}</span>
                <a
                  className="underline"
                  target="_blank"
                  rel="noopener noreferrer"
                  href={`https://github.com/${schedule.repository}/actions/runs/${schedule.confirmed_run}/artifacts/${schedule.artifact}`}
                >
                  Open GitHub artifact ↗
                </a>
                <details>
                  <summary>Encrypted file SHA-256</summary>
                  <code className="text-xs break-all">
                    {schedule.confirmed_digest}
                  </code>
                </details>
                {schedule.confirmed_digest &&
                  /^[a-f0-9]{64}$/.test(schedule.confirmed_digest) &&
                  Number.isSafeInteger(schedule.confirmed_revision) && (
                    <details className="min-w-0">
                      <summary className="cursor-pointer">
                        Verify this download offline
                      </summary>
                      <p className="my-2">
                        Extract the artifact. In a prepared PGArbor checkout,
                        replace DIRECTORY and KEY_FILE with your local paths.
                        Keep the private key outside GitHub.
                      </p>
                      <code className="block select-all break-all rounded-md bg-muted p-2 text-xs">
                        mise run verify-backup -- DIRECTORY KEY_FILE --revision{" "}
                        {schedule.confirmed_revision} --sha256{" "}
                        {schedule.confirmed_digest}
                      </code>
                      <a
                        className="underline"
                        href="/docs/platform/#automate-an-offline-backup-check"
                        target="_blank"
                        rel="noreferrer"
                      >
                        Setup and SQL checks ↗
                      </a>
                    </details>
                  )}
                <small>
                  Reported by the workflow. Check retention in GitHub and test a
                  restore.
                </small>
              </div>
            )}
            {!!schedule.stalled && (
              <strong role="alert">
                Upload unconfirmed after 15 minutes. Check Actions and update
                older workflows.
              </strong>
            )}
            {schedule.exported &&
              (!schedule.confirmed ||
                schedule.exported > schedule.confirmed) && (
                <a
                  className="underline"
                  target="_blank"
                  rel="noopener noreferrer"
                  href={
                    "https://github.com/" +
                    schedule.repository +
                    "/actions/runs/" +
                    schedule.run_id
                  }
                >
                  Revision {schedule.revision} sent {time(schedule.exported)} ·
                  Verify artifact ↗
                </a>
              )}
            {!schedule.exported && <p>No backup sent yet.</p>}
            {schedule.attempted &&
              schedule.attempted > (schedule.exported ?? 0) && (
                <p>
                  Last request started {time(schedule.attempted)}. Check GitHub
                  for completion.
                </p>
              )}
            <p className="text-xs">
              Install the workflow from the guide. Run this command to set or
              replace PGARBOR_BACKUP. Verify the artifact in Actions after the
              first run.
            </p>
            <Button
              variant="outline"
              disabled={disabled}
              onClick={() =>
                void perform(async () => {
                  await navigator.clipboard.writeText(
                    "gh variable set PGARBOR_BACKUP --repo '" +
                      schedule.repository +
                      "' --body '" +
                      schedule.id +
                      "'",
                  );
                  mark(true);
                })
              }
            >
              {copied ? "Command copied" : "Copy setup command"}
            </Button>
            <Button
              variant="outline"
              disabled={disabled}
              onClick={() => sync()}
            >
              Refresh backup status
            </Button>
            <Button
              variant="outline"
              disabled={disabled}
              onClick={() => {
                if (
                  confirm(
                    "Stop future exports? Existing GitHub artifacts remain until deleted or expired.",
                  )
                )
                  sync("DELETE", { id: schedule.id });
              }}
            >
              Revoke backup access
            </Button>
          </>
        )}
      </div>
    </details>
  );
}
