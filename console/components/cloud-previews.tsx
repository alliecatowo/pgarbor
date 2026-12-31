// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useState, useImperativeHandle, type Ref } from "react";
import { Copy, Download, GitPullRequest, RefreshCw } from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";
import { PreviewComparison } from "./preview-comparison";
import { RemovePreview } from "./remove-preview";
import { MigrationReceipt, type Receipt } from "./migration-receipt";
import TokenAccess from "./token-access";
import { checkCommand } from "@/lib/preview-check";
import { ReviewAccess } from "./preview-reviews";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
export type Preview = {
  check_connection?: string | null;
  token_count?: number;
  receipt?: Receipt | null;
  id: string;
  repository?: string | null;
  name: string;
  revision: number;
  source_revision: number;
  bytes: number;
  expires: number;
};
export function previewOrigin(p: Preview) {
  return p.source_revision === 0
    ? "From uploaded backup"
    : "From save " + p.source_revision;
}
export function previewLabel(p: Preview) {
  return p.repository ? p.repository + " #" + p.name.slice(3) : p.name;
}
const path = "/api/free/previews";
export function CloudPreviews({
  owner,
  revision,
  saves,
  ref,
  disabled,
  enter,
}: {
  owner: string;
  revision: number;
  saves: { revision: number; updated: string }[];
  ref: Ref<{ openFrom: (revision: number) => void }>;
  disabled: boolean;
  enter: (item: Preview) => Promise<void>;
}) {
  const [focus, pick] = useState(() => {
    const id =
      typeof window === "undefined"
        ? ""
        : new URLSearchParams(location.search).get("preview");
    return id && /^[a-f0-9-]{36}$/.test(id) ? id : "";
  });
  const [open, toggle] = useState(Boolean(focus));
  const [source, choose] = useState<number | null>(null);
  const [items, set] = useState<Preview[]>();
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");

  function openFrom(value: number | null) {
    set(undefined);
    fail("");
    choose(value);
    toggle(true);
  }
  useImperativeHandle(ref, () => ({ openFrom }));
  const [copied, mark] = useState("");
  const headers = (head: number) => ({
    "x-workspace-owner": owner,
    "x-revision": String(head),
    "content-type": "application/json",
  });
  const [refresh, reload] = useState(0);
  useEffect(() => {
    if (!open) return;
    const abort = new AbortController();
    fetch(path, {
      headers: { "x-workspace-owner": owner },
      cache: "no-store",
      signal: abort.signal,
    })
      .then(async (res) => {
        if (!res.ok) throw Error();
        const data = await res.json();
        if (!abort.signal.aborted) set(data.previews);
      })
      .catch(() => {
        if (!abort.signal.aborted)
          fail("Could not load previews. Refresh and sign in again.");
      });
    return () => abort.abort();
  }, [open, owner, refresh]);
  async function perform(fn: () => Promise<void>) {
    if (busy) return;
    lock(true);
    fail("");
    mark("");
    try {
      await fn();
    } catch (e) {
      fail(
        e instanceof Error && !(e instanceof TypeError)
          ? e.message
          : "Connection lost. Refresh to check the latest state.",
      );
    } finally {
      lock(false);
    }
  }
  async function create(name: string) {
    const historical = source !== null;
    const res = await fetch(historical ? path + "/history" : path, {
      method: "POST",
      headers: headers(revision),
      body: JSON.stringify(historical ? { name, source } : { name }),
    });
    if (!res.ok)
      throw Error(
        res.status === 429
          ? "Wait a minute before trying again."
          : res.status === 400
            ? "Choose a name starting with a letter or number. The pr- prefix is reserved."
            : "Check for a duplicate name or changed save. Reopen Projects and retry.",
      );
    pick((await res.json()).id);
    choose(null);
    set(undefined);
    reload((n) => n + 1);
  }
  async function download(item: Preview) {
    const res = await fetch(path + "?id=" + item.id, {
      headers: headers(item.revision),
      cache: "no-store",
    });
    if (!res.ok)
      throw Error("Preview changed or expired. Refresh before downloading.");
    const a = document.createElement("a");
    a.href = URL.createObjectURL(await res.blob());
    a.download =
      (item.repository ? item.repository.replace("/", "-") + "-" : "") +
      item.name +
      ".pga";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 30000);
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled}
        onClick={() => openFrom(null)}
      >
        <GitPullRequest />
        Database previews
      </Button>
      <Dialog
        open={open}
        onOpenChange={(v) => {
          if (!busy) {
            toggle(v);
            if (!v) {
              pick("");
              mark("");
              if (location.search.includes("preview="))
                history.replaceState(null, "", location.pathname);
            }
          }
        }}
      >
        <DialogContent className="grid-cols-1 max-h-[90dvh] overflow-y-auto sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>Database previews</DialogTitle>
            <DialogDescription>
              Copy all saved branches into a private database for up to 24
              hours. Changes stay here. Download a copy before it expires.
            </DialogDescription>
          </DialogHeader>
          <div className="flex items-center justify-between">
            <span className="text-sm font-medium">
              {items ? items.length + " of 2 active" : "Checking previews…"}
            </span>
            <Button
              variant="ghost"
              size="sm"
              disabled={busy}
              onClick={() => {
                fail("");
                set(undefined);
                reload((n) => n + 1);
              }}
            >
              <RefreshCw />
              Refresh
            </Button>
          </div>
          {error && (
            <p role="alert" className="text-sm text-destructive">
              {error}
            </p>
          )}
          {items && focus && !items.some((p) => p.id === focus) && (
            <p role="status">
              This preview expired, was removed or belongs to another account.
            </p>
          )}
          {items?.length === 2 && source !== null && (
            <p role="status">
              Both preview slots are full. Download and remove an unused preview
              to copy revision {source}.
            </p>
          )}
          {items?.map((p) => (
            <section
              className={
                "rounded-xl border p-3 grid gap-2 min-w-0 " +
                (p.id === focus ? "border-emerald-600 bg-emerald-50/60" : "")
              }
              key={p.id}
            >
              <strong className="break-all">
                {p.repository ? (
                  <a
                    className="underline"
                    href={
                      "https://github.com/" +
                      p.repository +
                      "/pull/" +
                      p.name.slice(3)
                    }
                    target="_blank"
                    rel="noopener noreferrer"
                  >
                    {previewLabel(p)} ↗
                  </a>
                ) : (
                  p.name
                )}
              </strong>
              <small>
                {previewOrigin(p)} · {Math.ceil(p.bytes / 1024)} KiB · Ends{" "}
                {new Date(p.expires * 1000).toLocaleString()}
              </small>
              <div className="flex flex-wrap gap-2">
                <Button
                  size="sm"
                  disabled={busy}
                  onClick={() => perform(() => enter(p))}
                >
                  Open preview
                </Button>
                <PreviewComparison
                  key={p.revision}
                  item={p}
                  label={previewLabel(p)}
                  owner={owner}
                  head={revision}
                  saves={saves}
                  disabled={busy}
                />
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() => perform(() => download(p))}
                >
                  <Download />
                  Download
                </Button>
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() =>
                    perform(async () => {
                      await navigator.clipboard.writeText(
                        location.origin + "/console?preview=" + p.id,
                      );
                      mark(p.id);
                    })
                  }
                >
                  <Copy />
                  {copied === p.id ? "Copied" : "Owner link"}
                </Button>
                {p.check_connection && p.repository && (
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={busy}
                    onClick={() =>
                      perform(async () => {
                        await navigator.clipboard.writeText(checkCommand(p));
                        mark("check-" + p.id);
                      })
                    }
                  >
                    <Copy />
                    {copied === "check-" + p.id
                      ? "Command copied"
                      : "Copy check command"}
                  </Button>
                )}
                <RemovePreview
                  id={p.id}
                  label={previewLabel(p)}
                  revision={p.revision}
                  headers={headers(p.revision)}
                  pr={!!p.repository}
                  receipt={!!p.receipt}
                  disabled={busy}
                  download={() => download(p)}
                  removed={() => {
                    pick("");
                    set(undefined);
                    fail("");
                    reload((n) => n + 1);
                  }}
                />
              </div>
              {p.receipt && (
                <MigrationReceipt
                  key={p.receipt.imageSha256}
                  receipt={p.receipt}
                  owner
                />
              )}
              <TokenAccess
                app
                initialTokens={p.token_count}
                preview={p.id}
                owner={owner}
                revision={p.revision}
                disabled={busy}
              />
              <ReviewAccess owner={owner} preview={p} />
            </section>
          ))}
          {items && items.length < 2 && (
            <form
              className="grid gap-2"
              onSubmit={(e) => {
                e.preventDefault();
                const name = String(new FormData(e.currentTarget).get("name"));
                void perform(() => create(name));
              }}
            >
              <label className="grid gap-2 text-sm font-medium">
                Source save
                <select
                  className="min-w-0 w-full rounded-md border p-2 bg-background text-sm"
                  disabled={busy}
                  value={source ?? ""}
                  onChange={(e) =>
                    choose(e.target.value ? Number(e.target.value) : null)
                  }
                >
                  <option value="">Current · {revision}</option>
                  {saves.map((s) => (
                    <option key={s.revision} value={s.revision}>
                      {s.revision} · {s.updated} UTC
                    </option>
                  ))}
                </select>
              </label>
              {source !== null && (
                <p className="text-xs text-muted-foreground">
                  Copy every branch from revision {source}, including records
                  since deleted. Your current project stays unchanged.
                </p>
              )}
              <label className="grid gap-2 text-sm font-medium">
                Preview name
                <Input
                  key={source ?? "current"}
                  defaultValue={source === null ? "" : "recovery-" + source}
                  name="name"
                  placeholder="checkout-migration"
                  pattern="[a-zA-Z0-9][a-zA-Z0-9_\-]{0,39}"
                  maxLength={40}
                  required
                />
              </label>
              <Button type="submit" disabled={busy}>
                Create preview
              </Button>
            </form>
          )}
          <small>
            Only your account can open a private link.{" "}
            <a
              href="/docs/platform/#database-previews"
              target="_blank"
              rel="noopener noreferrer"
              className="underline"
            >
              Set up automatic PR previews ↗
            </a>
          </small>
        </DialogContent>
      </Dialog>
    </>
  );
}
