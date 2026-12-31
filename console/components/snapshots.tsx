// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import dynamic from "next/dynamic";
import { useState } from "react";
import { Camera, GitBranch, History } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

export type Branch = {
  name: string;
  from: string;
  snapshots: { label: string; sequence: string }[];
};
type Point = { branch: string; label: string };

const SnapshotComparison = dynamic(() => import("./snapshot-comparison"));

export default function Snapshots({
  project,
  branches,
  active,
  disabled,
  inTransaction,
  cloud = false,
  preventSnapshot = false,
  rewind,
  save,
  restore,
}: {
  project?: { owner: string; revision: number };
  branches: Branch[];
  active: string;
  disabled: boolean;
  inTransaction: boolean;
  cloud?: boolean;
  preventSnapshot?: boolean;
  rewind?: (label: string, sequence: string) => void;
  save: (label: string) => void;
  restore: (point: Point, name: string) => void;
}) {
  const [comparison, compare] = useState<(Point & { sequence: string }) | null>(
    null,
  );
  const [dialog, open] = useState<Point | "save" | null>(null);
  const [target, confirmTarget] = useState<
    (Point & { sequence: string }) | null
  >(null);
  const [name, rename] = useState("");
  const source = dialog && dialog !== "save" ? dialog : null;
  const points = branches
    .flatMap((b) => b.snapshots.map((s) => ({ ...s, branch: b.name })))
    .sort(
      (a, b) =>
        b.sequence.length - a.sequence.length ||
        b.sequence.localeCompare(a.sequence),
    );
  const duplicate = source
    ? branches.some((b) => b.name === name)
    : points.some((p) => p.branch === active && p.label === name);
  return (
    <section className="panel mt-4" aria-label="Named snapshots">
      <div className="flex flex-wrap items-center justify-between gap-3 bg-emerald-50/60 p-4">
        <div className="min-w-0 flex-1 basis-64">
          <h2 className="flex items-center gap-2">
            <History className="size-5" />
            Snapshots
          </h2>
          <p className="mt-1 text-sm text-muted-foreground wrap-anywhere">
            {inTransaction ? (
              "Commit or roll back before using snapshots."
            ) : (
              <>
                Save a point on <strong>{active}</strong> and recover it as a
                separate branch.
              </>
            )}
          </p>
        </div>
        <Button
          disabled={disabled || preventSnapshot}
          onClick={() => {
            rename("");
            open("save");
          }}
        >
          <Camera />
          New snapshot
        </Button>
      </div>
      {comparison && project && (
        <SnapshotComparison
          key={project.owner + ":" + project.revision}
          {...project}
          point={comparison}
          close={() => compare(null)}
        />
      )}
      {points.map((p) => (
        <div
          key={JSON.stringify([p.branch, p.label])}
          className="flex flex-wrap items-center gap-3 border-t p-4"
        >
          <div className="min-w-0 flex-1 basis-40 break-all">
            <strong className="text-sm">{p.label}</strong>
            <p className="text-xs text-muted-foreground">
              {p.branch} · Commit {p.sequence}
            </p>
          </div>
          {project && (
            <Button
              variant="outline"
              disabled={disabled}
              aria-label={"Compare " + p.label + " with " + p.branch}
              onClick={() => compare(p)}
            >
              Compare
            </Button>
          )}
          {rewind && active === p.branch && active !== "main" && (
            <Button
              variant="outline"
              disabled={disabled}
              aria-label={"Rewind " + active + " to " + p.label}
              onClick={() => {
                rename("");
                confirmTarget(p);
              }}
            >
              <History /> Rewind branch
            </Button>
          )}
          <Button
            variant="outline"
            disabled={disabled}
            aria-label={"Restore " + p.label + " from " + p.branch}
            onClick={() => {
              rename("");
              open(p);
            }}
          >
            <GitBranch />
            Restore as branch
          </Button>
        </div>
      ))}
      <p className="border-t p-4 text-xs text-muted-foreground">
        {cloud
          ? "Snapshots are saved in the cloud database and count toward its 1 MiB limit. Each change uses one request and may expire the oldest save."
          : "Snapshots stay in this tab. Choose Files → Save .pga copy before refreshing to keep them."}
      </p>
      <Dialog
        open={!!target}
        onOpenChange={(v) => {
          if (!v) confirmTarget(null);
        }}
      >
        <DialogContent className="grid-cols-1 max-h-[90dvh] overflow-auto sm:max-w-md">
          <DialogHeader>
            <DialogTitle className="break-all">Rewind {active}?</DialogTitle>
            <DialogDescription className="break-words">
              Restore data and schema in the postgres database on this branch.
              Other branches keep their current data.
            </DialogDescription>
          </DialogHeader>
          {target && (
            <form
              className="grid gap-4 text-sm"
              onSubmit={(e) => {
                e.preventDefault();
                if (
                  disabled ||
                  !rewind ||
                  name !== active ||
                  target.branch !== active
                )
                  return;
                rewind(target.label, target.sequence);
                confirmTarget(null);
              }}
            >
              <div className="rounded-lg border p-3 break-all">
                <p className="text-muted-foreground">
                  Snapshot · commit {target.sequence}
                </p>
                <strong>{target.label}</strong>
              </div>
              <p>
                Your current state will stay on a new{" "}
                <code>before-rewind-…</code> branch. Anyone with access to all
                branches can read that copy.
              </p>
              <p className="rounded-lg bg-amber-50 p-3 text-amber-950">
                Apps using this branch will see the restored data immediately.
                The oldest project save may expire.
              </p>
              <label className="grid gap-2 break-all">
                Type {active} to confirm
                <Input
                  value={name}
                  required
                  autoComplete="off"
                  autoCapitalize="none"
                  onChange={(e) => rename(e.target.value)}
                />
              </label>
              <div className="flex flex-wrap justify-end gap-2">
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => confirmTarget(null)}
                >
                  Cancel
                </Button>
                <Button
                  type="submit"
                  disabled={
                    disabled || name !== active || target.branch !== active
                  }
                >
                  Rewind and keep backup
                </Button>
              </div>
            </form>
          )}
        </DialogContent>
      </Dialog>
      <Dialog
        open={!!dialog}
        onOpenChange={(v) => {
          if (!v) open(null);
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>
              {source ? "Restore as a new branch" : "New snapshot"}
            </DialogTitle>
            <DialogDescription className="break-words">
              {source ? (
                <>
                  Open <strong>{source.label}</strong> from{" "}
                  <strong>{source.branch}</strong> on a new branch. The source
                  stays unchanged. Only the postgres database returns to the
                  saved state.
                </>
              ) : (
                <>
                  Capture committed data and schema in the postgres database on{" "}
                  <strong>{active}</strong>. Editor text and session settings
                  stay out of the snapshot.
                </>
              )}
            </DialogDescription>
          </DialogHeader>
          <form
            className="space-y-4"
            onSubmit={(e) => {
              e.preventDefault();
              if (disabled || duplicate) return;
              if (source) restore(source, name);
              else save(name);
              open(null);
            }}
          >
            <label className="grid gap-2 text-sm font-medium">
              {source ? "Recovery branch name" : "Snapshot name"}
              <Input
                required
                value={name}
                onChange={(e) => rename(e.target.value)}
                placeholder={source ? "restored-prices" : "before-price-change"}
                maxLength={64}
                pattern="[a-zA-Z0-9_][a-zA-Z0-9_.\-]{0,63}"
                title="Start with a letter, digit or underscore. Dots and dashes are also allowed after that."
              />
            </label>
            {duplicate && (
              <p role="alert" className="text-sm text-destructive">
                {source
                  ? "That branch already exists."
                  : "That snapshot already exists on this branch."}
              </p>
            )}
            <Button type="submit" disabled={disabled || duplicate || !name}>
              {source ? "Restore and switch" : "Save snapshot"}
            </Button>
          </form>
        </DialogContent>
      </Dialog>
    </section>
  );
}
