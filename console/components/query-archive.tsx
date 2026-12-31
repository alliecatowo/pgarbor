// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { LockKeyhole, FileKey, ArchiveRestore } from "lucide-react";
import { download, encryptor, newKey, unlock } from "@/lib/age-files";
import { titleKey, validLibrary } from "@/lib/query-library.mjs";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

const format = "pgarbor-saved-queries-v1";
export type Entry = { title: string; statement: string };
type Item = Entry & { include: boolean };

export function QueryArchive({
  queries,
  busy,
  read,
  restore,
}: {
  queries: Entry[];
  busy: boolean;
  read: () => Promise<Entry[]>;
  restore: (entries: Entry[]) => Promise<boolean>;
}) {
  const [recipient, address] = useState("");
  const [backup, setBackup] = useState<File>();
  const [key, setKey] = useState<File>();
  const [items, preview] = useState<Item[]>([]);
  const [working, lock] = useState(false);
  const [error, fail] = useState("");
  const [reset, clear] = useState(0);
  const disabled = busy || working;
  const remaining = 20 - queries.length;
  const taken = new Set(queries.map((q) => titleKey(q.title)));
  const selected = items
    .filter((q) => q.include)
    .map(({ title, statement }) => ({ title: title.trim(), statement }));
  const conflicts = selected.some((q) => taken.has(titleKey(q.title)));
  const warning =
    selected.length === 0
      ? "Choose at least one query."
      : selected.length > remaining
        ? "Select fewer queries to fit the library."
        : conflicts
          ? "Rename or deselect titles already saved."
          : !validLibrary(selected)
            ? "Use unique, nonempty titles up to 64 characters."
            : "";
  function edit(index: number, change: Partial<Item>) {
    preview(items.map((q, i) => (i === index ? { ...q, ...change } : q)));
    fail("");
  }
  async function perform(action: () => Promise<void>) {
    if (disabled) return;
    lock(true);
    fail("");
    try {
      await action();
    } catch (e) {
      fail(
        e instanceof Error && !(e instanceof TypeError)
          ? e.message
          : "Could not complete this action. Check your files and connection.",
      );
    } finally {
      lock(false);
    }
  }
  async function save() {
    const writer = await encryptor(recipient);
    const all = await read();
    if (!all.length) throw Error("The library is empty. Refresh the list.");
    const text = JSON.stringify({
      format,
      queries: all.map(({ title, statement }) => ({ title, statement })),
    });
    const bytes = await writer.encrypt(new TextEncoder().encode(text));
    download("pgarbor-queries.json.age", new Blob([new Uint8Array(bytes)]));
  }
  async function inspect() {
    if (!backup || !key) return;
    preview([]);
    if (!backup.size || backup.size > 1048576)
      throw Error("Choose an encrypted query library up to 1 MiB.");
    const file = await unlock(backup, key);
    try {
      const value = JSON.parse(
        new TextDecoder("utf-8", { fatal: true }).decode(
          await file.arrayBuffer(),
        ),
      );
      if (value?.format !== format || !validLibrary(value.queries))
        throw Error();
      preview(
        value.queries.map(({ title, statement }: Entry) => ({
          title: title.trim(),
          statement,
          include: !taken.has(titleKey(title)),
        })),
      );
    } catch {
      throw Error(
        "Choose a valid PGArbor query library. Database backups open in Back up & verify.",
      );
    }
  }
  function discard() {
    preview([]);
    setBackup(undefined);
    setKey(undefined);
    clear((n) => n + 1);
    fail("");
  }
  return (
    <div className="grid min-w-0 gap-4 rounded-lg border p-3 text-sm">
      <div className="grid min-w-0 gap-2">
        <strong>Encrypted library backup</strong>
        <p>
          Save all titles and SQL, including comments and literals. Filters and
          unsaved drafts are excluded. Keep your private key separate.
        </p>
        <Button
          size="sm"
          variant="outline"
          disabled={disabled || !queries.length}
          onClick={() => void perform(async () => address(await newKey()))}
        >
          <FileKey />
          Download new library key
        </Button>
        <label>
          Public age recipient
          <Input
            disabled={disabled}
            autoComplete="off"
            spellCheck={false}
            placeholder="age1…"
            maxLength={3000}
            value={recipient}
            onChange={(e) => address(e.target.value.trim())}
          />
        </label>
        <Button
          size="sm"
          disabled={disabled || !queries.length || !recipient}
          onClick={() => void perform(save)}
        >
          <LockKeyhole />
          Back up all queries
        </Button>
      </div>
      <div className="grid min-w-0 gap-2 border-t pt-3" key={reset}>
        <strong>Restore saved queries</strong>
        <p>
          Check a trusted archive here. The key stays on this device. Review the
          SQL before adding it to this project.
        </p>
        <label className="min-w-0">
          Encrypted query library
          <Input
            type="file"
            disabled={disabled}
            accept=".age"
            onChange={(e) => {
              setBackup(e.target.files?.[0]);
              preview([]);
              fail("");
            }}
          />
        </label>
        <label className="min-w-0">
          Library recovery key
          <Input
            type="file"
            disabled={disabled}
            onChange={(e) => {
              setKey(e.target.files?.[0]);
              preview([]);
              fail("");
            }}
          />
        </label>
        <Button
          size="sm"
          variant="outline"
          disabled={disabled || !backup || !key}
          onClick={() => void perform(inspect)}
        >
          Preview queries locally
        </Button>
      </div>
      {items.length > 0 && (
        <>
          <div className="grid min-w-0 gap-2 max-h-72 overflow-y-auto">
            {items.map((q, i) => (
              <div
                key={i}
                className="min-w-0 grid gap-1 rounded-md bg-muted p-2"
              >
                <label className="flex gap-2 items-center">
                  <input
                    type="checkbox"
                    disabled={disabled}
                    checked={q.include}
                    onChange={(e) => edit(i, { include: e.target.checked })}
                  />
                  Include query {i + 1}
                </label>
                <Input
                  aria-label={"Restore title " + (i + 1)}
                  disabled={disabled}
                  maxLength={64}
                  value={q.title}
                  onChange={(e) => edit(i, { title: e.target.value })}
                />
                {taken.has(titleKey(q.title)) && (
                  <small>Already saved · rename to add a copy</small>
                )}
                <pre className="max-h-32 overflow-auto rounded bg-slate-950 text-white text-xs p-2">
                  {q.statement}
                </pre>
              </div>
            ))}
          </div>
          <p>
            {selected.length} selected · {remaining} spaces left. Only selected
            titles and SQL go to the cloud. Nothing runs or replaces existing
            queries.
          </p>
          {warning && <small role="status">{warning}</small>}
          <div className="flex flex-wrap gap-2">
            <Button
              size="sm"
              variant="outline"
              disabled={disabled}
              onClick={discard}
            >
              Discard preview
            </Button>
            <Button
              size="sm"
              disabled={disabled || !!warning}
              onClick={() =>
                void perform(async () => {
                  if (await restore(selected)) discard();
                })
              }
            >
              <ArchiveRestore />
              Add selected queries
            </Button>
          </div>
        </>
      )}
      {working && <small role="status">Working…</small>}
      {error && (
        <p role="alert" className="text-rose-800">
          {error}
        </p>
      )}
    </div>
  );
}
