// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Download, HardDrive, Upload } from "lucide-react";
import { digest } from "./review-origin";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import type { Branch } from "./snapshots";

type Check = {
  filename: string;
  image: ArrayBuffer;
  hash: string;
  branches: { name: string; tables: number; snapshots: number }[];
};

// Open the file in a disposable engine. Never switch the active editor's branch.
async function inspect(file: File): Promise<Check> {
  if (!file.size || file.size > 1048576)
    throw Error("Choose a nonempty .pga file up to 1 MiB.");
  const image = await file.arrayBuffer();
  const hash = await digest(image);
  const worker = new Worker("/runtime/engine.js", { type: "module" });
  try {
    return await new Promise((resolve, reject) => {
      const branches: Check["branches"] = [];
      let queue: Branch[] | undefined;
      const timer = setTimeout(
        () => reject(Error("Backup check timed out.")),
        30000,
      );
      const fail = () => {
        clearTimeout(timer);
        reject(
          Error(
            "Could not open every branch. Check the backup and engine version.",
          ),
        );
      };
      worker.onerror = fail;
      worker.onmessage = ({ data }) => {
        if (data.error || !Array.isArray(data.schema)) return fail();
        if (!queue) {
          if (!Array.isArray(data.directory)) return fail();
          queue = data.directory.slice();
          if (!queue?.some((b) => b.name === "main")) return fail();
          queue.sort((a, b) =>
            a.name === "main" ? -1 : b.name === "main" ? 1 : 0,
          );
        }
        const branch = queue.shift();
        if (!branch || branch.name !== data.active) return fail();
        branches.push({
          name: branch.name,
          tables: new Set(data.schema.map((row: string[]) => row[0])).size,
          snapshots: branch.snapshots.length,
        });
        if (queue.length) worker.postMessage({ branch: queue[0].name });
        else {
          clearTimeout(timer);
          resolve({ image, hash, branches, filename: file.name });
        }
      };
      worker.postMessage({ image });
    });
  } finally {
    worker.terminate();
  }
}
type Props = {
  disabled: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
} & (
  | { source: string; read: () => Promise<ArrayBuffer> }
  | { source: null; restore: (name: string, backup: Check) => Promise<void> }
);
export default function CloudBackup(props: Props) {
  const [checked, setChecked] = useState<Check>();
  const [current, setCurrent] = useState<string>();
  const [checking, setChecking] = useState(false);
  return (
    <details className="min-w-0 border-y py-3 text-sm">
      <summary className="cursor-pointer font-medium">
        <HardDrive className="inline mr-1" size={16} />
        {props.source !== null ? "Back up & verify" : "Restore from backup"}
      </summary>
      <div className="mt-3 grid min-w-0 gap-3">
        {props.source !== null && (
          <Button
            variant="outline"
            disabled={props.disabled}
            onClick={() =>
              props.perform(async () => {
                const bytes = await props.read();
                setCurrent(await digest(bytes));
                const a = document.createElement("a");
                a.href = URL.createObjectURL(new Blob([bytes]));
                a.download = props.source + ".pga";
                a.click();
                setTimeout(() => URL.revokeObjectURL(a.href), 5000);
              })
            }
          >
            <Download />
            Download cloud backup
          </Button>
        )}
        <p className="text-xs text-muted-foreground">
          All saved branches and snapshots. Keep the unencrypted file private.
          Save history and access settings stay in the cloud.
        </p>
        <label>
          Check a trusted .pga locally
          <Input
            type="file"
            accept=".pga"
            disabled={props.disabled}
            onChange={(e) => {
              const file = e.target.files?.[0];
              e.target.value = "";
              setChecked(undefined);
              if (file)
                void props.perform(async () => {
                  setChecking(true);
                  try {
                    const result = await inspect(file);
                    setCurrent(undefined);
                    setChecked(result);
                    if (props.source !== null)
                      setCurrent(await digest(await props.read()));
                  } finally {
                    setChecking(false);
                  }
                });
            }}
          />
        </label>
        {checking && <span role="status">Opening branches locally…</span>}
        {checked && (
          <div className="grid gap-2 min-w-0">
            <strong role="status">
              {props.source === null
                ? "Ready to restore"
                : !current
                  ? "Local check passed. Cloud match unconfirmed."
                  : current === checked.hash
                    ? "Matches this cloud save"
                    : "Different from this cloud save"}
            </strong>
            <span className="break-all">
              {checked.filename} · {checked.image.byteLength.toLocaleString()}{" "}
              bytes
            </span>
            <ul className="max-h-40 overflow-auto divide-y">
              {checked.branches.map((b) => (
                <li key={b.name} className="py-1 break-all">
                  <b>{b.name}</b> · {b.tables} public{" "}
                  {b.tables === 1 ? "table" : "tables"} · {b.snapshots}{" "}
                  {b.snapshots === 1 ? "snapshot" : "snapshots"}
                </li>
              ))}
            </ul>
            <small className="break-all font-mono">
              File SHA-256 {checked.hash}
            </small>
            {props.source === null && (
              <form
                className="grid gap-3"
                onSubmit={(e) => {
                  e.preventDefault();
                  const name = String(
                    new FormData(e.currentTarget).get("name"),
                  ).trim();
                  void props.perform(() => props.restore(name, checked));
                }}
              >
                <label>
                  Restored project name
                  <Input
                    name="name"
                    required
                    defaultValue="Recovered"
                    maxLength={48}
                    pattern="[a-zA-Z0-9][a-zA-Z0-9 ._\-]{0,47}"
                  />
                </label>
                <Button type="submit" disabled={props.disabled}>
                  <Upload />
                  Upload and restore
                </Button>
              </form>
            )}
          </div>
        )}
      </div>
    </details>
  );
}
