// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Button } from "./ui/button";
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
  disabled,
  perform,
}: {
  owner: string;
  revision: number;
  recipient: string;
  disabled: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
}) {
  const [schedule, set] = useState<Schedule | null>();
  const [copied, mark] = useState(false);
  function sync(method = "GET", body?: object) {
    void perform(async () => {
      mark(false);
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
      set((await res.json()).backup);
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
            <label>
              Backup repository
              <Input
                required
                name="repository"
                placeholder="owner/repo"
                maxLength={140}
              />
            </label>
            <label>
              Backup repository ID
              <Input
                required
                name="repository_id"
                pattern="[1-9][0-9]{0,19}"
                inputMode="numeric"
              />
            </label>
            <label>
              Backup owner ID
              <Input
                required
                name="repository_owner_id"
                pattern="[1-9][0-9]{0,19}"
                inputMode="numeric"
              />
            </label>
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
