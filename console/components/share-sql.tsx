// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";

import { useState, useSyncExternalStore } from "react";
import { Share2, Link2 } from "lucide-react";
import { toast } from "sonner";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

import type { Starter } from "@/lib/starters";
import { readSql, sqlPath } from "@/lib/sql-link";
function subscribe(change: () => void) {
  window.addEventListener("hashchange", change);
  return () => window.removeEventListener("hashchange", change);
}
export function ShareSql({
  template,
  text,
  locked,
  load,
}: {
  template?: Starter;
  text: string;
  locked: boolean;
  load: (sql: string) => void;
}) {
  const hash = useSyncExternalStore(
    subscribe,
    () => location.hash,
    () => "",
  );
  const incoming = hash.startsWith("#sql=");
  const [sharing, setSharing] = useState(false);
  const sql = incoming ? readSql(hash) : sharing ? text : "";
  const path = sharing && !incoming ? sqlPath(sql, template?.id) : "";
  const link = path && location.origin + path;
  function close() {
    setSharing(false);
    if (incoming) {
      window.history.replaceState(
        window.history.state,
        "",
        location.pathname + location.search,
      );
      window.dispatchEvent(new Event("hashchange"));
    }
  }
  return (
    <>
      <Button
        variant="ghost"
        size="icon-sm"
        title="Share SQL"
        aria-label="Share SQL"
        disabled={locked || !text.trim()}
        onClick={() => setSharing(true)}
      >
        <Share2 />
      </Button>
      <Dialog
        open={sharing || incoming}
        onOpenChange={(value) => {
          if (!value) close();
        }}
      >
        <DialogContent className="max-h-[90dvh] grid-cols-1 overflow-y-auto sm:max-w-lg">
          <DialogHeader className="pr-6">
            <DialogTitle>
              {incoming
                ? sql
                  ? "Review shared SQL"
                  : "Invalid SQL link"
                : "Share SQL"}
            </DialogTitle>
            <DialogDescription>
              {incoming
                ? sql
                  ? "Check this code before replacing your editor text. Only Run SQL or the keyboard shortcut will execute it."
                  : "Ask the sender for a new link. Your editor is unchanged."
                : link
                  ? `Anyone with the link can read this entire query, including comments and values. Remove secrets first. The link opens the ${template?.name ?? "festival"} demo without your data or edits to the database.`
                  : "Shorten your query to 4,096 UTF-8 bytes or less to share it."}
            </DialogDescription>
          </DialogHeader>
          {(incoming ? sql : link) && (
            <pre
              dir="ltr"
              className="max-h-[34dvh] overflow-auto rounded-lg border bg-muted p-3 font-mono text-xs leading-5 whitespace-pre-wrap wrap-anywhere"
            >
              {sql}
            </pre>
          )}
          {link && (
            <Input
              aria-label="SQL link"
              readOnly
              value={link}
              onFocus={(event) => event.currentTarget.select()}
            />
          )}
          <div className="flex flex-wrap justify-end gap-2">
            <Button variant="outline" onClick={close}>
              {incoming ? "Keep editor" : "Cancel"}
            </Button>
            {incoming && sql && (
              <Button
                disabled={locked}
                onClick={() => {
                  load(sql);
                  close();
                }}
              >
                Load into editor
              </Button>
            )}
            {link && (
              <Button
                onClick={async () => {
                  try {
                    await navigator.clipboard.writeText(link);
                    close();
                    toast.success("SQL link copied");
                  } catch {
                    toast.error("Select the link and copy it manually.");
                  }
                }}
              >
                <Link2 />
                Copy link
              </Button>
            )}
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
