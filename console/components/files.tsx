"use client";
import { startWorker } from "@/lib/browser-engine";
import type { ReviewOrigin } from "./review-origin";
import type { Branch } from "./snapshots";
import { WorkspaceLink } from "./reviews";
import { useEffect, useRef, useState } from "react";
import {
  Download,
  FileSpreadsheet,
  FolderOpen,
  LoaderCircle,
} from "lucide-react";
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
  importCsv,
  pilot,
  disabled,
  save,
  replace,
}: {
  importCsv: () => void;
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
  const [preview, setPreview] = useState<{
    data: Opened;
    active: string;
    choose: (name: string) => void;
  } | null>(null);
  const pending = useRef<Worker | null>(null);
  const timer = useRef<number | undefined>(undefined);
  function cancel() {
    pending.current?.terminate();
    pending.current = null;
    clearTimeout(timer.current);
  }
  useEffect(() => cancel, []);
  function stop() {
    cancel();
    setPreview(null);
    setLoading(false);
  }
  function close() {
    stop();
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
    let candidate: Worker;
    try {
      candidate = new Worker("/runtime/engine.js", { type: "module" });
    } catch {
      setLoading(false);
      setError(
        "Could not start the database worker. Your workspace is unchanged.",
      );
      return;
    }
    pending.current = candidate;
    function reject(
      message = "Could not open this database. Check the file and branch.",
    ) {
      if (pending.current !== candidate) return;
      stop();
      setError(message + " Your workspace is unchanged.");
    }
    function startTimeout() {
      timer.current = window.setTimeout(
        () => reject("Database check timed out after 30 seconds."),
        30000,
      );
    }
    candidate.onerror = () => reject();
    const originalHash = location.hash;
    let branches: string[] | undefined;
    let expected = "main";
    function choose(name: string) {
      if (candidate !== pending.current || name === expected) return;
      expected = name;
      setPreview(null);
      setLoading(true);
      startTimeout();
      candidate.postMessage({ branch: name });
    }
    candidate.onmessage = ({ data }) => {
      if (pending.current !== candidate) return;
      if (
        data.error ||
        !data.schema ||
        !data.directory ||
        data.txn !== "I" ||
        data.active !== expected
      )
        return reject();
      if (!branches) {
        if (!data.branches) return reject();
        branches = data.branches;
        if (branch) {
          expected = branch;
          candidate.postMessage({ fork: branch, branch: "main" });
          return;
        }
      }
      clearTimeout(timer.current);
      const opened = {
        directory: data.directory,
        schema: data.schema,
        branches: branches!,
      };
      if (!branch) {
        setLoading(false);
        setPreview({ data: opened, active: expected, choose });
        return;
      }
      if (location.hash !== originalHash) return close();
      pending.current = null;
      dismiss();
      replace(candidate, file.name, opened, branch, origin);
    };
    startTimeout();
    try {
      const image = await file.arrayBuffer();
      if (pending.current === candidate)
        startWorker(candidate, { image }, [image]);
    } catch {
      reject();
    }
  }
  const tables = [...new Set(preview?.data.schema.map(([table]) => table))];
  const snapshots =
    preview?.data.directory.find((b) => b.name === preview.active)?.snapshots ??
    [];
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
        <DialogContent className="max-h-[90dvh] grid-cols-[minmax(0,1fr)] overflow-y-auto">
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
            <Button
              variant="outline"
              disabled={disabled || loading}
              onClick={() => {
                close();
                importCsv();
              }}
            >
              <FileSpreadsheet />
              Import CSV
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
              className="min-w-0"
              disabled={disabled || loading}
              onChange={(e) => {
                setError("");
                stop();
                const selected = e.target.files?.[0] ?? null;
                setFile(selected);
                if (selected) void load(selected);
              }}
            />
            <p className="text-sm text-muted-foreground">
              Up to 16 MiB. Replacing this workspace clears the current
              database, editor and history. Save a copy first to keep your data.
            </p>
            {loading && (
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span role="status" className="flex items-center gap-2 text-sm">
                  <LoaderCircle className="size-4 animate-spin" />
                  Checking database…
                </span>
                <Button variant="outline" onClick={stop}>
                  Cancel check
                </Button>
              </div>
            )}
            {error && (
              <p role="alert" className="text-sm text-red-700">
                {error}
              </p>
            )}
            {file &&
              !loading &&
              !preview &&
              file.size > 0 &&
              file.size <= limit && (
                <Button
                  variant="outline"
                  disabled={disabled}
                  onClick={() => load(file)}
                >
                  Retry check
                </Button>
              )}
            {preview && file && (
              <>
                <div className="grid min-w-0 gap-2 rounded-lg border bg-muted/40 p-3 text-sm">
                  <div className="flex items-center justify-between gap-2">
                    <label htmlFor="open-branch" className="font-medium">
                      Open branch
                    </label>
                    <span className="text-xs text-muted-foreground">
                      {Math.ceil(file.size / 1024).toLocaleString()} KiB
                    </span>
                  </div>
                  <select
                    id="open-branch"
                    className="h-9 w-full min-w-0 rounded-md border bg-background px-2"
                    value={preview.active}
                    onChange={(e) => preview.choose(e.target.value)}
                  >
                    {preview.data.directory.map(({ name }) => (
                      <option key={name} value={name}>
                        {name}
                      </option>
                    ))}
                  </select>
                  <div
                    role="status"
                    className="grid gap-1 break-all text-xs text-muted-foreground"
                  >
                    <p>
                      Public tables ({tables.length}){" "}
                      {tables.slice(0, 5).join(", ")}
                      {tables.length > 5 && "…"}
                    </p>
                    <p>
                      Snapshots ({snapshots.length}){" "}
                      {snapshots
                        .slice(0, 3)
                        .map((s) => s.label)
                        .join(", ")}
                      {snapshots.length > 3 && "…"}
                    </p>
                  </div>
                </div>
                <Button
                  disabled={disabled}
                  onClick={() => {
                    const candidate = pending.current;
                    if (!candidate) return;
                    pending.current = null;
                    close();
                    replace(candidate, file.name, preview.data, preview.active);
                  }}
                >
                  Replace workspace
                </Button>
              </>
            )}
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
