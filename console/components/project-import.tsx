// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { FileUp } from "lucide-react";
import { inspect, BackupPreview, type Check } from "./cloud-backup";
import type { Preview } from "./cloud-previews";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import dynamic from "next/dynamic";
const Query = dynamic(() => import("./backup-query"));

type Props = {
  disabled: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
  username: string;
} & (
  | { project: null; create: (name: string, file: Check) => Promise<void> }
  | {
      project: string;
      revision: number;
      owner: string;
      openPreview: (item: Preview) => Promise<void>;
    }
);

export function ProjectImport(props: Props) {
  const [file, show] = useState<Check>();
  const [error, fail] = useState("");
  const [checking, check] = useState(false);
  async function choose(input: File) {
    show(undefined);
    fail("");
    check(true);
    try {
      if (!input.name.toLowerCase().endsWith(".pga"))
        throw Error("Convert the source database to a .pga file first.");
      show(await inspect(input));
    } catch (e) {
      fail(e instanceof Error ? e.message : "Could not open this file.");
    } finally {
      check(false);
    }
  }
  return (
    <details className="grid min-w-0 rounded-xl border bg-white p-4 text-sm">
      <summary className="cursor-pointer font-medium">
        <FileUp className="inline mr-2" size={16} />
        Import a database
      </summary>
      <div className="mt-3 grid min-w-0 grid-cols-1 gap-3">
        <p>
          Choose a trusted .pga file up to 1 MiB. Convert{" "}
          <a
            className="underline"
            href="/docs/postgres/"
            target="_blank"
            rel="noopener"
          >
            PostgreSQL
          </a>{" "}
          or{" "}
          <a
            className="underline"
            href="/docs/sqlite/"
            target="_blank"
            rel="noopener"
          >
            SQLite
          </a>{" "}
          tables locally first. Use disposable development data only.
        </p>
        <p>
          Check the file in this tab before uploading. The entire file includes
          all branches, snapshots and historical pages.
        </p>
        <label>
          Local database file
          <Input
            type="file"
            accept=".pga"
            disabled={props.disabled}
            onChange={(e) => {
              const input = e.target.files?.[0];
              e.target.value = "";
              if (input) void props.perform(() => choose(input));
            }}
          />
        </label>
        {checking && <span role="status">Checking branches locally…</span>}
        {error && <span role="alert">{error}</span>}
        {file && (
          <div key={file.hash} className="grid min-w-0 grid-cols-1 gap-3">
            <strong role="status" className="break-all">
              {file.filename} · {file.image.byteLength.toLocaleString()} bytes ·
              Checked locally
            </strong>
            <div className="max-h-48 overflow-auto divide-y">
              {file.branches.map((branch) => (
                <div className="py-2 break-all" key={branch.name}>
                  <b>{branch.name}</b> · {branch.snapshots} snapshots
                  <p className="text-xs text-muted-foreground">
                    {Object.keys(branch.schema).join(", ") ||
                      "No public tables"}
                  </p>
                </div>
              ))}
            </div>
            <Query importing image={file.image} branches={file.branches} />
            <p className="break-words">
              Signed in as <b>{props.username}</b>.{" "}
              {props.project === null ? (
                "Create your one private project."
              ) : (
                <>
                  Keep <b>{props.project}</b> unchanged. This import uses one
                  private preview slot for 24 hours.
                </>
              )}
            </p>
            {props.project === null ? (
              <form
                className="grid min-w-0 gap-3"
                onSubmit={(e) => {
                  e.preventDefault();
                  const name = String(
                    new FormData(e.currentTarget).get("name"),
                  ).trim();
                  void props.perform(() => props.create(name, file));
                }}
              >
                <label>
                  Imported project name
                  <Input
                    required
                    disabled={props.disabled}
                    name="name"
                    defaultValue="Imported"
                    maxLength={48}
                    pattern="[a-zA-Z0-9][a-zA-Z0-9 ._\-]{0,47}"
                  />
                </label>
                <Button disabled={props.disabled} type="submit">
                  Upload new project
                </Button>
              </form>
            ) : (
              <BackupPreview importing backup={file} {...props} />
            )}
          </div>
        )}
      </div>
    </details>
  );
}
