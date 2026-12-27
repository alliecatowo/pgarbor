"use client";
import type { ReviewOrigin } from "./review-origin";
import type { Branch } from "./snapshots";
import { WorkspaceLink } from "./reviews";
import { useEffect, useRef, useState } from "react";
import { Download, FolderOpen } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Dialog,
  DialogContent,
  DialogTitle,
  DialogDescription,
  DialogHeader,
  DialogTrigger,
} from "@/components/ui/dialog";

export type Opened = {
  directory: Branch[];
  branches: string[];
  schema: string[][];
};
const limit = 16 * 1024 * 1024;

export default function Files({
  pilot,
  disabled,
  save,
  replace,
}: {
  pilot: boolean;
  disabled: boolean;
  save: () => void;
  replace: (
    candidate: Worker,
    name: string,
    data: Opened,
    branch?: string,
    origin?: ReviewOrigin,
  ) => void;
}) {
  const [open, setOpen] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [file, setFile] = useState<File | null>(null);
  const pending = useRef<Worker | null>(null);
  const timer = useRef<number | undefined>(undefined);
  function cancel() {
    pending.current?.terminate();
    pending.current = null;
    clearTimeout(timer.current);
  }
  useEffect(() => cancel, []);
  function close() {
    cancel();
    setLoading(false);
    setOpen(false);
    setError("");
    setFile(null);
  }
  function dismiss() {
    close();
    history.replaceState(
      history.state,
      "",
      location.pathname + location.search,
    );
    window.dispatchEvent(new HashChangeEvent("hashchange"));
  }
  async function load(file: File, branch?: string, origin?: ReviewOrigin) {
    if (disabled || pending.current) return;
    if (!file.size || file.size > limit) {
      setError("Choose a nonempty file up to 16 MiB.");
      return;
    }
    setLoading(true);
    setError("");
    const candidate = new Worker("/runtime/engine.js", { type: "module" });
    pending.current = candidate;
    function reject() {
      if (pending.current !== candidate) return;
      cancel();
      setLoading(false);
      setError(
        "Could not open this database. Check the file and its main branch. Your workspace is unchanged.",
      );
    }
    candidate.onerror = reject;
    const originalHash = location.hash;
    let opened: Opened | undefined;
    candidate.onmessage = ({ data }) => {
      if (pending.current !== candidate) return;
      if (data.error || !data.schema || data.txn !== "I") return reject();
      if (!opened) {
        if (!data.branches || !data.directory) return reject();
        opened = data;
        if (branch) {
          candidate.postMessage({ fork: branch, branch: "main" });
          return;
        }
      } else {
        if (data.active !== branch || !data.directory) return reject();
        opened.directory = data.directory;
      }
      if (branch && location.hash !== originalHash) return close();
      pending.current = null;
      if (branch) dismiss();
      else close();
      replace(candidate, file.name, opened!, branch, origin);
    };
    timer.current = window.setTimeout(reject, 30000);
    try {
      const image = await file.arrayBuffer();
      if (pending.current === candidate)
        candidate.postMessage({ image }, [image]);
    } catch {
      reject();
    }
  }
  return (
    <>
      {pilot && !open && (
        <WorkspaceLink
          disabled={disabled || loading}
          load={load}
          error={error}
          cancel={dismiss}
        />
      )}
      <Dialog open={open} onOpenChange={(v) => (v ? setOpen(true) : close())}>
        <DialogTrigger
          render={<Button variant="outline" disabled={disabled} />}
        >
          <FolderOpen />
          Files
        </DialogTrigger>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Database files</DialogTitle>
            <DialogDescription>
              Work with a local copy in this tab. Your file stays on this
              device.
            </DialogDescription>
          </DialogHeader>
          <div className="grid gap-3">
            <p className="text-sm">
              A copy includes every branch, snapshot, role and historical page.
              Keep it private. Editor text and query history are excluded.
            </p>
            <Button
              disabled={disabled || loading}
              onClick={() => {
                close();
                save();
              }}
            >
              <Download />
              Save .pga copy
            </Button>
          </div>
          <div className="grid gap-3 border-t pt-4">
            <label htmlFor="file" className="font-medium">
              Open a trusted .pga file
            </label>
            <Input
              id="file"
              type="file"
              accept=".pga"
              disabled={loading}
              onChange={(e) => {
                setError("");
                setFile(e.target.files?.[0] ?? null);
              }}
            />
            <p className="text-sm text-muted-foreground">
              Up to 16 MiB. Opens on main and replaces this tab’s database,
              editor and history. Save a copy first to keep your changes.
            </p>
            {error && (
              <p role="alert" className="text-sm text-red-700">
                {error}
              </p>
            )}
            <Button
              variant="outline"
              disabled={disabled || loading || !file}
              onClick={() => file && load(file)}
            >
              {loading ? "Checking database…" : "Replace workspace"}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
