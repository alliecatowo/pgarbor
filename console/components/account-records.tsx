// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { accountRecords } from "@/lib/account-records";
import { download, encryptor, newKey } from "@/lib/age-files";
import { Input } from "./ui/input";
import { Button } from "./ui/button";

export function AccountRecords({
  owner,
  username,
  busy,
  perform,
}: {
  owner: string;
  username: string;
  busy: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
}) {
  const [recipient, setRecipient] = useState("");
  const [message, notify] = useState("");
  async function save() {
    notify("");
    const writer = await encryptor(recipient.trim());
    try {
      const records = await accountRecords(owner, username);
      const bytes = await writer.encrypt(
        new TextEncoder().encode(JSON.stringify(records, null, 2)),
      );
      download(
        "pgarbor-account.json.age",
        new Blob([new Uint8Array(bytes)], { type: "application/octet-stream" }),
      );
      notify(
        "Download requested. Verify the file with your private key before closing your account.",
      );
    } catch {
      notify(
        "Export failed. Refresh Projects, check your sign-in and retry. No partial report was saved.",
      );
    }
  }
  return (
    <details className="rounded-xl border p-3 text-sm">
      <summary className="font-medium cursor-pointer">
        Export account records
      </summary>
      <div className="grid min-w-0 gap-3 mt-3">
        <p>
          Save sign-in details, session and passkey labels, up to 200 security
          events, 31 days of usage and your pilot preferences as encrypted JSON.
          These records can change during export.
        </p>
        <p>
          Back up databases and saved queries separately. Credentials and
          project access reports are excluded.
        </p>
        <Button
          type="button"
          variant="outline"
          disabled={busy}
          onClick={() =>
            perform(async () => {
              notify("");
              setRecipient(await newKey());
            })
          }
        >
          Create account export key
        </Button>
        <label className="grid gap-1 min-w-0">
          Account export recipient
          <Input
            value={recipient}
            autoComplete="off"
            spellCheck={false}
            placeholder="age1…"
            disabled={busy}
            onChange={(e) => {
              setRecipient(e.target.value);
              notify("");
            }}
          />
        </label>
        <p>
          Use your own public age recipient or create a key above. Store the
          downloaded private key separately. Anyone with the key and file can
          read the report.
        </p>
        <Button
          type="button"
          disabled={busy || !recipient.trim()}
          onClick={() => perform(save)}
        >
          Download encrypted records
        </Button>
        {message && <p role="status">{message}</p>}
        <a
          className="underline"
          target="_blank"
          rel="noopener noreferrer"
          href="/docs/platform/#export-account-records"
        >
          How to open your report ↗
        </a>
      </div>
    </details>
  );
}
