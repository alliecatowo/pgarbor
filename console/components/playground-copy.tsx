// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState, useEffect } from "react";
import { CloudUpload, CheckCircle2 } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
import type { Branch } from "./snapshots";
import { digest } from "./review-origin";

type Account = {
  username: string;
  owner: string;
  workplace?: unknown;
  project: { name: string; revision: number } | null;
};

async function account(signal: AbortSignal): Promise<Account | null> {
  const res = await fetch("/api/free/me", {
    cache: "no-store",
    redirect: "error",
    signal,
  });
  if (res.status === 401) return null;
  if (!res.ok) throw Error();
  return res.json();
}

export default function PlaygroundCopy({
  image,
  branches,
  name,
  close,
}: {
  image: ArrayBuffer;
  branches: Branch[];
  name: string;
  close: () => void;
}) {
  const [user, setUser] = useState<Account | null>();
  const [error, fail] = useState("");
  const [refresh, recheck] = useState(0);
  const [saving, lock] = useState(false);
  const [done, finish] = useState("");
  const tooLarge = image.byteLength > 1048576;
  const project = user?.project;
  useEffect(() => {
    if (tooLarge) return;
    const controller = new AbortController();
    account(AbortSignal.any([controller.signal, AbortSignal.timeout(15000)]))
      .then((current) => {
        if (!controller.signal.aborted) setUser(current);
      })
      .catch(() => {
        if (!controller.signal.aborted)
          fail(
            "Could not check your account. Download a local file if Cloud is unavailable.",
          );
      });
    return () => controller.abort();
  }, [refresh, tooLarge]);

  async function upload(label: string) {
    if (!user || user.workplace || saving || tooLarge) return;
    if (
      project &&
      (!/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,39}$/.test(label) || /^pr-/i.test(label))
    ) {
      fail("Choose a valid preview name without the reserved pr- prefix.");
      return;
    }
    if (!project && !/^[a-zA-Z0-9][a-zA-Z0-9 ._-]{0,47}$/.test(label)) {
      fail(
        "Use up to 48 letters, numbers, spaces, dots, underscores or hyphens. Start with a letter or number.",
      );
      return;
    }
    fail("");
    lock(true);
    try {
      // A different tab may have changed accounts or created a project.
      const current = await account(AbortSignal.timeout(15000));
      if (
        !current ||
        current.owner !== user.owner ||
        current.workplace ||
        current.project?.revision !== project?.revision
      ) {
        fail(
          "Account or project changed. Check your account again before uploading.",
        );
        return;
      }
      const headers = {
        "x-workspace-owner": user.owner,
        "x-revision": String(project?.revision ?? 0),
      };
      const response = await fetch(
        project ? "/api/free/previews/backup" : "/api/free/workspace",
        {
          method: "PUT",
          headers: {
            ...headers,
            "x-project-name": label,
            "content-type": "application/octet-stream",
          },
          redirect: "error",
          body: image,
          signal: AbortSignal.timeout(20000),
        },
      );
      if (response.status === 409) {
        fail(
          project
            ? "Check the current project, preview name and available preview slots. Existing copies were left unchanged."
            : "The account or project changed. Check your account again. No existing project was replaced.",
        );
        return;
      }
      if (response.status === 429) {
        fail("Too many requests. Wait a minute and check your account again.");
        return;
      }
      if (!response.ok) throw Error();
      const preview = project ? (await response.json()).preview : null;
      const revision = project
        ? preview.revision
        : Number(response.headers.get("x-revision"));
      if (!Number.isSafeInteger(revision) || revision < 1) throw Error();
      const result = await fetch(
        project
          ? "/api/free/previews?id=" + encodeURIComponent(preview.id)
          : "/api/free/workspace",
        {
          headers: { ...headers, "x-revision": String(revision) },
          cache: "no-store",
          redirect: "error",
          signal: AbortSignal.timeout(20000),
        },
      );
      if (
        !result.ok ||
        (!project && Number(result.headers.get("x-revision")) !== revision) ||
        (await digest(await result.arrayBuffer())) !== (await digest(image))
      )
        throw Error();
      finish(label);
    } catch {
      fail(
        "Could not verify the copy. Check Projects in a new tab before retrying. Your playground is still here.",
      );
    } finally {
      lock(false);
    }
  }

  return (
    <Dialog
      open
      onOpenChange={(v) => {
        if (!v && !saving) close();
      }}
    >
      <DialogContent
        showCloseButton={!saving}
        className="grid-cols-1 max-h-[90dvh] overflow-auto text-sm"
      >
        <DialogHeader>
          <DialogTitle>
            {done ? "Cloud copy verified" : "Save a cloud copy"}
          </DialogTitle>
          <DialogDescription>
            {done
              ? "The downloaded copy matched this database. Changes you make here stay in this tab."
              : "This playground stays open. Nothing is uploaded until you confirm."}
          </DialogDescription>
        </DialogHeader>
        <div className="rounded-xl border bg-muted/40 p-3 grid gap-2">
          <strong>
            {Math.ceil(image.byteLength / 1024)} KiB · {branches.length}{" "}
            {branches.length === 1 ? "branch" : "branches"} ·{" "}
            {branches.reduce((sum, b) => sum + b.snapshots.length, 0)} snapshots
          </strong>
          <div className="flex flex-wrap gap-1">
            {branches.map((b) => (
              <code
                key={b.name}
                className="rounded-md border bg-background px-2 py-1 break-all"
              >
                {b.name}
              </code>
            ))}
          </div>
          <p>
            Includes every branch, snapshot and historical page. Editor text and
            query history stay here. Use disposable data only.
          </p>
        </div>
        {error && (
          <p role="alert" className="text-red-700">
            {error}
          </p>
        )}
        {tooLarge ? (
          <p role="alert">
            The free limit is 1 MiB. Use Files → Save .pga copy to keep this
            database offline.
          </p>
        ) : done ? (
          <div className="grid gap-3">
            <strong className="flex items-center gap-2 break-all">
              <CheckCircle2 className="shrink-0 text-emerald-700" />
              {done}
            </strong>
            <p>
              {project
                ? "Open Projects → Database previews within 24 hours. Your original project is unchanged."
                : "Open Projects and choose a branch to continue working on the saved copy."}
            </p>
            <Button onClick={close}>Keep working here</Button>
          </div>
        ) : (
          <>
            {user === undefined ? (
              !error && <p role="status">Checking your account…</p>
            ) : !user ? (
              <p>
                Sign in or create a free account in a new tab. Come back here
                and check your account to choose where to save.
              </p>
            ) : user.workplace ? (
              <p>
                Work profiles cannot own projects. Sign in with a personal
                account in another tab.
              </p>
            ) : (
              <form
                className="grid gap-3 min-w-0 break-words"
                onSubmit={(e) => {
                  e.preventDefault();
                  void upload(
                    String(new FormData(e.currentTarget).get("name")),
                  );
                }}
              >
                <p className="break-words">
                  Signed in as <strong>{user.username}</strong>
                </p>
                <p>
                  {project ? (
                    <>
                      Keep <strong>{project.name}</strong> unchanged. Use one of
                      two private preview slots for 24 hours. This copy appears
                      as an uploaded backup.
                    </>
                  ) : (
                    "Create your one free private project. You can open it later in Cloud SQL or the browser editor."
                  )}
                </p>
                <label className="grid gap-1">
                  {project ? "Preview name" : "Project name"}
                  <Input
                    required
                    name="name"
                    disabled={saving}
                    maxLength={project ? 40 : 48}
                    defaultValue={project ? "playground" : name}
                  />
                </label>
                {project && (
                  <small>
                    Start with a letter or number. Use letters, numbers, hyphens
                    or underscores. The pr- prefix is reserved.
                  </small>
                )}
                <Button disabled={saving} type="submit">
                  <CloudUpload />
                  {saving
                    ? "Saving and verifying…"
                    : project
                      ? "Upload private preview"
                      : "Upload new project"}
                </Button>
              </form>
            )}
            {(user !== undefined || error) && (
              <Button
                disabled={saving}
                variant="outline"
                onClick={() => {
                  fail("");
                  setUser(undefined);
                  recheck((v) => v + 1);
                }}
              >
                Check account again
              </Button>
            )}
          </>
        )}
        {!tooLarge && (
          <a
            className="underline text-center"
            href="/console"
            target="_blank"
            rel="noopener noreferrer"
          >
            {user === null ? "Sign in or create account ↗" : "Open Projects ↗"}
          </a>
        )}
      </DialogContent>
    </Dialog>
  );
}
