// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import {
  readManifest,
  type Manifest,
  type Confirmation,
} from "@/lib/backup-manifest";
import { startWorker } from "@/lib/browser-engine";
import { useState } from "react";
import { LockKeyhole, Download, HardDrive, Upload } from "lucide-react";
import dynamic from "next/dynamic";
import type { Preview } from "./cloud-previews";
import type { BackupBranch } from "./backup-query";
import { BackupSchedule } from "./backup-schedule";
import { digest } from "./review-origin";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import type { Branch } from "./snapshots";

const HistoryReview = dynamic(() => import("./history-review"));
const BackupQuery = dynamic(() => import("./backup-query"));

export type Check = {
  filename: string;
  image: ArrayBuffer;
  hash: string;
  encryptedHash?: string;
  branches: BackupBranch[];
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
        const schema: Record<string, string[]> = Object.create(null);
        for (const [table, column] of data.schema)
          (schema[table] ??= []).push(column);
        branches.push({
          name: branch.name,
          schema,
          snapshots: branch.snapshots.length,
        });
        if (queue.length) worker.postMessage({ branch: queue[0].name });
        else {
          clearTimeout(timer);
          resolve({ image, hash, branches, filename: file.name });
        }
      };
      startWorker(worker, { image });
    });
  } finally {
    worker.terminate();
  }
}
function download(name: string, blob: Blob) {
  const a = document.createElement("a");
  a.href = URL.createObjectURL(blob);
  a.download = name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 5000);
}

async function unlock(file: File, key: File) {
  if (!key.size || key.size > 16384)
    throw Error("Choose a single age identity file up to 16 KiB.");
  const { Decrypter } = await import("age-encryption");
  try {
    const identities = (await key.text())
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter((line) => line && !line.startsWith("#"));
    if (identities.length !== 1 || !identities[0].startsWith("AGE-SECRET-KEY-"))
      throw Error();
    const reader = new Decrypter();
    reader.addIdentity(identities[0]);
    const bytes = await reader.decrypt(
      new Uint8Array(await file.arrayBuffer()),
    );
    return new File([new Uint8Array(bytes)], file.name);
  } catch {
    throw Error("Cannot unlock backup. Check the age key and file integrity.");
  }
}

type Props = {
  disabled: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
} & (
  | {
      source: string;
      owner: string;
      revision: number;
      read: () => Promise<ArrayBuffer>;
      projectName: string;
      openPreview: (item: Preview) => Promise<void>;
      replace: (backup: Check) => Promise<void>;
    }
  | { source: null; restore?: (name: string, backup: Check) => Promise<void> }
);
export default function CloudBackup(props: Props) {
  const restore = props.source === null ? props.restore : undefined;
  const local = props.source === null && !restore;
  const [checked, setChecked] = useState<Check>();
  const [current, setCurrent] = useState<{
    hash: string;
    image: ArrayBuffer;
  }>();
  const [preview, showPreview] = useState(false);
  const [checking, setChecking] = useState(false);
  const [recipient, setRecipient] = useState("");
  const [locked, setLocked] = useState<File>();
  const [artifact, setArtifact] = useState<{
    hash: string;
    manifest?: Manifest;
  }>();
  const [confirmation, setConfirmation] = useState<Confirmation>();
  function choose(files: File[]) {
    setLocked(undefined);
    setChecked(undefined);
    setCurrent(undefined);
    setArtifact(undefined);
    showPreview(false);
    void props.perform(async () => {
      const manifest = files.find((f) => f.name === "manifest.json");
      const file = files.find((f) => f.name === "project.pga.age");
      if (
        files.length !== 1 ||
        manifest ||
        files[0].name.toLowerCase().endsWith(".json")
      ) {
        if (files.length !== 2 || !manifest || !file)
          throw Error(
            "Choose one backup or select project.pga.age and manifest.json together.",
          );
        await prepare(file, await readManifest(manifest));
      } else if (files[0].name.toLowerCase().endsWith(".age")) {
        await prepare(files[0]);
      } else await verify(files[0]);
    });
  }
  async function prepare(file: File, manifest?: Manifest) {
    if (!file.size || file.size > 1048576 + 8192)
      throw Error(
        "Choose an encrypted PGArbor backup up to 1 MiB plus the age header.",
      );
    const bytes = await file.arrayBuffer();
    const hash = await digest(bytes);
    if (manifest && manifest.sha256 !== hash)
      throw Error(
        "Backup checksum differs from manifest.json. Extract both files from the same run.",
      );
    setArtifact({ hash, manifest });
    // Unlock the same bytes we checked even if a local file changes later.
    setLocked(new File([bytes], file.name));
  }
  async function verify(file: File, key?: File) {
    setChecking(true);
    try {
      const result = await inspect(key ? await unlock(file, key) : file);
      if (key) result.encryptedHash = artifact?.hash;
      setChecked(result);
      setLocked(undefined);
      if (props.source !== null) {
        const image = await props.read();
        setCurrent({ image, hash: await digest(image) });
      }
    } finally {
      setChecking(false);
    }
  }
  return (
    <details
      open={local || undefined}
      className="min-w-0 border-y py-3 text-sm"
    >
      <summary className="cursor-pointer font-medium">
        <HardDrive className="inline mr-1" size={16} />
        {local
          ? "Local recovery"
          : props.source !== null
            ? "Back up & verify"
            : "Restore from backup"}
      </summary>
      <div className="mt-3 grid min-w-0 gap-3">
        {props.source !== null && (
          <>
            <p className="text-xs text-muted-foreground">
              Encrypt all saved branches and snapshots in this browser. Keep the
              secret key separate from your backup. PGArbor cannot recover a
              lost key.
            </p>
            <Button
              variant="outline"
              disabled={props.disabled}
              onClick={() =>
                props.perform(async () => {
                  const age = await import("age-encryption");
                  const key = await age.generateIdentity();
                  const address = await age.identityToRecipient(key);
                  download(
                    "pgarbor-" + crypto.randomUUID().slice(0, 8) + ".key",
                    new Blob(["# public key: " + address + "\n" + key + "\n"], {
                      type: "text/plain",
                    }),
                  );
                  setRecipient(address);
                })
              }
            >
              Download new recovery key
            </Button>
            <label>
              Public age recipient
              <Input
                value={recipient}
                maxLength={3000}
                autoComplete="off"
                spellCheck={false}
                placeholder="age1…"
                disabled={props.disabled}
                onChange={(e) => setRecipient(e.target.value.trim())}
              />
            </label>
            <Button
              disabled={props.disabled || !recipient}
              onClick={() =>
                props.perform(async () => {
                  const { Encrypter } = await import("age-encryption");
                  const writer = new Encrypter();
                  try {
                    if (!recipient.startsWith("age1")) throw Error();
                    writer.addRecipient(recipient);
                  } catch {
                    throw Error(
                      "Enter a valid public age recipient beginning with age1.",
                    );
                  }
                  const bytes = await props.read();
                  const encrypted = await writer.encrypt(new Uint8Array(bytes));
                  download(
                    props.source + ".pga.age",
                    new Blob([new Uint8Array(encrypted)]),
                  );
                })
              }
            >
              <LockKeyhole />
              Download encrypted backup
            </Button>
            <BackupSchedule
              owner={props.owner}
              revision={props.revision}
              onConfirmation={setConfirmation}
              recipient={recipient}
              disabled={props.disabled}
              perform={props.perform}
            />
            <details>
              <summary className="cursor-pointer">Unencrypted export</summary>
              <p className="my-2 text-xs">
                Anyone with the .pga file can read the database.
              </p>
              <Button
                variant="outline"
                disabled={props.disabled}
                onClick={() =>
                  props.perform(async () =>
                    download(
                      props.source + ".pga",
                      new Blob([await props.read()]),
                    ),
                  )
                }
              >
                <Download />
                Download cloud backup
              </Button>
            </details>
          </>
        )}
        <p className="text-xs text-muted-foreground">
          Check a trusted .pga or .pga.age file here before relying on it.
          Backups exclude save history and access settings. For a GitHub backup,
          extract the archive and select <code>project.pga.age</code> and{" "}
          <code>manifest.json</code> together.
        </p>
        <label
          className={
            checked ? "cursor-pointer underline focus-within:ring-2" : undefined
          }
        >
          <span className={checked ? "sr-only" : undefined}>
            Check backup locally
          </span>
          {checked && "Choose a different backup"}
          <span className={checked ? "sr-only" : "block"}>
            <Input
              type="file"
              multiple
              accept=".pga,.age,.json"
              disabled={props.disabled}
              onChange={(e) => {
                const files = Array.from(e.target.files ?? []);
                e.target.value = "";
                if (files.length) choose(files);
              }}
            />
          </span>
        </label>
        {artifact &&
          (!checked || artifact.manifest || props.source !== null) && (
            <div
              className="grid gap-2 rounded-md border p-3 text-xs"
              aria-live="polite"
            >
              {artifact.manifest && (
                <>
                  <strong>
                    File matches manifest · Revision{" "}
                    {artifact.manifest.revision}
                  </strong>
                  <span>
                    Received by workflow{" "}
                    {new Date(artifact.manifest.received).toLocaleString()}. The
                    manifest alone cannot prove the source.
                  </span>
                </>
              )}
              {props.source !== null &&
                (confirmation ? (
                  <div>
                    {confirmation.digest !== artifact.hash ? (
                      <strong>
                        Different from the last confirmed upload. This may be an
                        older or manual backup.
                      </strong>
                    ) : artifact.manifest &&
                      String(confirmation.revision) !==
                        artifact.manifest.revision ? (
                      <strong role="alert">
                        File matches the upload but the manifest revision
                        conflicts. Check the original GitHub run before
                        restoring.
                      </strong>
                    ) : (
                      <strong>
                        Matches confirmed GitHub upload · Revision{" "}
                        {confirmation.revision}
                      </strong>
                    )}
                    <p>
                      Schedule checked{" "}
                      {new Date(confirmation.checked * 1000).toLocaleString()}.
                      Refresh backup status for the latest confirmation.
                    </p>
                  </div>
                ) : (
                  <span>
                    Open Daily backups with GitHub and refresh backup status to
                    compare with a confirmed upload.
                  </span>
                ))}
              {!checked && (
                <span className="break-all font-mono">
                  Encrypted file SHA-256 {artifact.hash}
                </span>
              )}
            </div>
          )}
        {locked && (
          <label className="break-all">
            Recovery key for {locked.name}
            <Input
              type="file"
              disabled={props.disabled}
              onChange={(e) => {
                const key = e.target.files?.[0];
                e.target.value = "";
                if (key) void props.perform(() => verify(locked, key));
              }}
            />
            <span className="text-xs text-muted-foreground">
              Unlocks locally.{" "}
              {restore &&
                "Only the decrypted database is uploaded when you confirm a restore."}
            </span>
          </label>
        )}
        {checking && <span role="status">Opening branches locally…</span>}
        {checked && (
          <div className="grid gap-2 min-w-0">
            <strong role="status">
              {local
                ? "Opened locally"
                : props.source === null
                  ? "Ready to restore"
                  : !current
                    ? "Local check passed. Cloud match unconfirmed."
                    : current.hash === checked.hash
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
                  <b>{b.name}</b> · {Object.keys(b.schema).length} public{" "}
                  {Object.keys(b.schema).length === 1 ? "table" : "tables"} ·{" "}
                  {b.snapshots} {b.snapshots === 1 ? "snapshot" : "snapshots"}
                </li>
              ))}
            </ul>
            <small className="break-all font-mono">
              Database SHA-256 {checked.hash}
            </small>
            {checked.encryptedHash && (
              <details className="min-w-0">
                <summary className="cursor-pointer text-xs">
                  Encrypted file SHA-256
                </summary>
                <small className="block break-all font-mono">
                  {checked.encryptedHash}
                </small>
              </details>
            )}
            <BackupQuery image={checked.image} branches={checked.branches} />
            {props.source !== null && (
              <BackupPreview key={checked.hash} backup={checked} {...props} />
            )}
            {props.source !== null &&
              current &&
              current.hash !== checked.hash && (
                <>
                  <Button
                    variant="outline"
                    disabled={props.disabled}
                    onClick={() => showPreview(true)}
                  >
                    Preview backup restore
                  </Button>
                  {preview && (
                    <HistoryReview
                      head={props.revision}
                      source={null}
                      current={current.image}
                      previous={checked.image}
                      close={() => {
                        if (!props.disabled) showPreview(false);
                      }}
                    >
                      <ReplaceBackup backup={checked} {...props} />
                    </HistoryReview>
                  )}
                </>
              )}
            {local && checked.encryptedHash && (
              <details>
                <summary className="cursor-pointer">
                  Export decrypted database
                </summary>
                <p className="my-2 text-xs">
                  Anyone with this file can read every branch and snapshot.
                  Store it securely.
                </p>
                <Button
                  type="button"
                  variant="outline"
                  onClick={() =>
                    download("recovered.pga", new Blob([checked.image]))
                  }
                >
                  <Download /> Download unencrypted copy
                </Button>
              </details>
            )}
            {restore && (
              <form
                className="grid gap-3"
                onSubmit={(e) => {
                  e.preventDefault();
                  const name = String(
                    new FormData(e.currentTarget).get("name"),
                  ).trim();
                  void props.perform(() => restore(name, checked));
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

function BackupPreview({
  backup,
  owner,
  revision,
  disabled,
  perform,
  openPreview,
}: Extract<Props, { source: string }> & { backup: Check }) {
  const [item, setItem] = useState<Preview>();
  const [error, setError] = useState("");
  async function upload(name: string) {
    setError("");
    try {
      const response = await fetch("/api/free/previews/backup", {
        method: "PUT",
        headers: {
          "content-type": "application/octet-stream",
          "x-workspace-owner": owner,
          "x-revision": String(revision),
          "x-project-name": name,
        },
        body: backup.image,
      });
      if (response.status === 409)
        return setError(
          "Refresh Projects and check the current save, available preview slots and name.",
        );
      if (response.status === 429)
        return setError("Too many preview requests. Try again in a minute.");
      if (!response.ok) throw Error();
      const { preview }: { preview: Preview } = await response.json();
      const check = await fetch(
        "/api/free/previews?id=" + encodeURIComponent(preview.id),
        {
          cache: "no-store",
          headers: {
            "x-workspace-owner": owner,
            "x-revision": String(preview.revision),
          },
        },
      );
      if (
        !check.ok ||
        (await digest(await check.arrayBuffer())) !== backup.hash
      )
        throw Error();
      setItem(preview);
    } catch {
      setError(
        "Could not verify the upload. Check Database previews before retrying.",
      );
    }
  }
  return (
    <details className="rounded-lg border p-3">
      <summary className="cursor-pointer font-medium">
        Restore to preview
      </summary>
      <p className="my-2 text-xs">
        Upload all decrypted branches and snapshots to a private copy for 24
        hours. The key stays here. This uses one of two preview slots and leaves
        your project unchanged.
      </p>
      {item ? (
        <div className="grid gap-2">
          <p role="status">Preview verified against your backup.</p>
          <p className="text-xs">
            Run a query and choose Recover rows to copy selected results into
            your project.
          </p>
          <Button
            disabled={disabled}
            onClick={() => void perform(() => openPreview(item))}
          >
            Open restored preview
          </Button>
        </div>
      ) : (
        <form
          className="grid gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            const name = String(new FormData(e.currentTarget).get("name"));
            void perform(() => upload(name));
          }}
        >
          <label>
            Backup preview name
            <Input
              name="name"
              required
              maxLength={40}
              pattern="(?![Pp][Rr]-)[a-zA-Z0-9][a-zA-Z0-9_\-]{0,39}"
              defaultValue={"backup-" + backup.hash.slice(0, 8)}
              disabled={disabled}
            />
          </label>
          <Button disabled={disabled} type="submit">
            Upload to preview
          </Button>
          {error && <p role="alert">{error}</p>}
        </form>
      )}
    </details>
  );
}
function ReplaceBackup({
  backup,
  projectName,
  disabled,
  perform,
  replace,
}: Extract<Props, { source: string }> & { backup: Check }) {
  const [name, typeName] = useState("");
  const [error, fail] = useState("");
  return (
    <section className="rounded-lg border border-destructive/40 p-3 grid gap-3 min-w-0 text-sm">
      <strong className="break-all">
        Replace {projectName} with {backup.filename}?
      </strong>
      <p>
        This uploads the decrypted database. Your current save moves into
        history and the oldest save may expire. Download any saves you need
        first.
      </p>
      <p>
        Active editors and integrations may access the restored data. Review
        access before bringing back deleted records.
      </p>
      <label className="break-all">
        Type {projectName} to confirm
        <Input
          autoComplete="off"
          disabled={disabled}
          value={name}
          onChange={(e) => typeName(e.target.value)}
        />
      </label>
      {error && <p role="alert">{error}</p>}
      <Button
        variant="destructive"
        disabled={disabled || name !== projectName}
        onClick={() =>
          void perform(async () => {
            fail("");
            try {
              await replace(backup);
            } catch (e) {
              typeName("");
              fail(
                e instanceof Error
                  ? e.message
                  : "Check Projects before trying again.",
              );
              // The dialog unmounts when the save advances, even if verification fails.
              throw e;
            }
          })
        }
      >
        {disabled ? "Restoring…" : "Replace all branches"}
      </Button>
    </section>
  );
}
