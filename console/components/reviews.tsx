"use client";
import { useState, useSyncExternalStore } from "react";
import { GitPullRequest, Link2, ArrowUpRight } from "lucide-react";
import { usageKey } from "./usage";
import useSWR, { SWRConfig, useSWRConfig } from "swr";
import { toast } from "sonner";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
import type { Project, ProjectList } from "./projects";
type Review = {
  scriptBytes: number | null;
  id: string;
  name: string;
  expires: string;
  pins: { repository: string; number: number; sha: string }[];
};
type List = {
  appRepositories: string[];
  repositories: string[];
  reviews: Review[];
};
const endpoint = (team: string) =>
  "/api/teams/" + encodeURIComponent(team) + "/reviews";
async function list(url: string): Promise<List | null> {
  const res = await fetch(url, { cache: "no-store" });
  if (res.status === 404) return null;
  if (!res.ok)
    throw Error("Sign in and select the right organization in Teams.");
  return res.json();
}
async function post(url: string, body: object) {
  const res = await fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!res.ok)
    throw Error(
      (await res.json().catch(() => null))?.message ||
        "Check your team access and try again.",
    );
  return res;
}
function Pins({ review }: { review: Review }) {
  return (
    <div className="grid gap-1 text-sm">
      <b className="break-all">{review.name}</b>
      {review.scriptBytes && (
        <Badge variant="secondary">
          Attached SQL · {review.scriptBytes.toLocaleString()} bytes
        </Badge>
      )}
      {review.pins.map(({ repository, number, sha }) => (
        <div
          key={repository + number}
          className="flex flex-wrap items-center gap-2"
        >
          <a
            className="break-all underline"
            href={"https://github.com/" + repository + "/pull/" + number}
            target="_blank"
            rel="noreferrer"
          >
            {repository}#{number}
          </a>
          <a
            className="font-mono text-xs bg-muted px-2 rounded"
            href={"https://github.com/" + repository + "/commit/" + sha}
            title={sha}
            target="_blank"
            rel="noreferrer"
          >
            {sha.slice(0, 8)}
          </a>
        </div>
      ))}
      <small>Expires {new Date(review.expires).toLocaleString()}</small>
    </div>
  );
}
export function Reviews({
  team,
  org,
  user,
  projects,
}: {
  team: string;
  org: string;
  user: string;
  projects: { name: string; id: string }[];
}) {
  const { mutate: refresh } = useSWRConfig();
  const url = endpoint(team);
  const { data, error, mutate } = useSWR([url, org, user], () => list(url), {
    shouldRetryOnError: false,
    refreshInterval: 60000,
  });
  const [busy, setBusy] = useState(false);
  if (error) return <p role="alert">Review links unavailable.</p>;
  if (!data) return null;
  async function submit(
    body: object,
    form: HTMLFormElement | undefined = undefined,
    file?: File,
  ) {
    setBusy(true);
    try {
      if (file?.name) {
        if (!file.size || file.size > 32768)
          throw Error("Choose a nonempty SQL file up to 32 KiB.");
        let migration;
        try {
          migration = new TextDecoder("utf-8", { fatal: true }).decode(
            await file.arrayBuffer(),
          );
        } catch {
          throw Error("Choose a UTF-8 SQL file.");
        }
        await post(url, { ...body, migration });
      } else await post(url, body);
      form?.reset();
      await Promise.all([mutate(), refresh(usageKey(org, user))]);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Review unavailable");
    } finally {
      setBusy(false);
    }
  }
  return (
    <section className="mt-4 border-t pt-4 space-y-3">
      <h3 className="flex items-center gap-2 font-semibold">
        <GitPullRequest size={16} />
        PR reviews <Badge variant="secondary">{data.reviews.length} / 5</Badge>
      </h3>
      <p className="text-sm text-muted-foreground">
        Pin up to five PRs to one snapshot for 24 hours. Each teammate with
        export access opens a separate branch. PR code never runs.
      </p>
      {projects.length > 0 && data.reviews.length < 5 ? (
        <form
          className="grid gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            const form = e.currentTarget,
              values = new FormData(form);
            void submit(
              {
                action: "create",
                id: values.get("id"),
                refs: String(values.get("refs"))
                  .trim()
                  .toLowerCase()
                  .split(/[\s,]+/),
              },
              form,
              values.get("migration") as File,
            );
          }}
        >
          <select aria-label="Review snapshot" name="id">
            {projects.map((p) => (
              <option key={p.id} value={p.id}>
                {p.name}
              </option>
            ))}
          </select>
          <Input
            aria-label="Pull requests"
            name="refs"
            maxLength={900}
            required
            placeholder={data.repositories[0] + "#123"}
          />
          <small>Separate PRs with spaces.</small>
          <ul aria-label="Approved repositories" className="grid gap-1 text-xs">
            {data.repositories.map((repo) => (
              <li key={repo} className="flex flex-wrap items-center gap-2">
                <span className="break-all font-mono">{repo}</span>
                <Badge variant="outline">
                  {data.appRepositories.includes(repo)
                    ? "GitHub App"
                    : "Public API"}
                </Badge>
              </li>
            ))}
          </ul>
          <details className="text-sm">
            <summary>Attach migration SQL</summary>
            <p className="my-2 text-xs text-muted-foreground">
              Optional · Up to 32 KiB. Creating the link stores this file with
              the review. Teammates with export access can read it. Exclude
              secrets and customer data.
            </p>
            <Input
              type="file"
              name="migration"
              aria-label="Attach SQL file"
              accept=".sql"
              disabled={busy}
            />
          </details>
          <Button type="submit" disabled={busy}>
            Create review link
          </Button>
        </form>
      ) : (
        <small>
          {projects.length
            ? "Retire a link to make room."
            : "Start with a ready orchard or blank project."}
        </small>
      )}
      {data.reviews.map((r) => {
        const path = "/#review=" + team + "/" + r.id;
        return (
          <article className="rounded-lg border p-3 space-y-3" key={r.id}>
            <Pins review={r} />
            <div className="flex flex-wrap gap-2 items-center">
              <a href={path} target="_blank" rel="noopener">
                Open review <ArrowUpRight size={14} />
              </a>
              <Button
                variant="outline"
                onClick={() =>
                  navigator.clipboard.writeText(location.origin + path).then(
                    () => toast.success("Review link copied"),
                    () => toast.error("Clipboard unavailable"),
                  )
                }
              >
                <Link2 />
                Copy link
              </Button>
              <Button
                variant="ghost"
                disabled={busy}
                onClick={() => submit({ action: "retire", id: r.id })}
              >
                Retire
              </Button>
            </div>
          </article>
        );
      })}
    </section>
  );
}
function subscribe(cb: () => void) {
  window.addEventListener("hashchange", cb);
  return () => window.removeEventListener("hashchange", cb);
}
export function WorkspaceLink({
  disabled,
  load,
  error,
  cancel,
}: {
  disabled: boolean;
  load: (file: File, branch: string, migration?: string) => void;
  error: string;
  cancel: () => void;
}) {
  const hash = useSyncExternalStore(
    subscribe,
    () => location.hash,
    () => "",
  );
  const match = /^#(review|snapshot)=([a-zA-Z0-9_-]+)\/([0-9a-f-]{36})$/.exec(
    hash,
  );
  return match ? (
    <SWRConfig key={hash} value={{ provider: () => new Map() }}>
      <WorkspaceDialog
        snapshot={match[1] === "snapshot"}
        team={match[2]}
        id={match[3]}
        disabled={disabled}
        load={load}
        error={error}
        cancel={cancel}
      />
    </SWRConfig>
  ) : null;
}
function WorkspaceDialog({
  snapshot,
  team,
  id,
  disabled,
  load,
  error,
  cancel,
}: {
  snapshot: boolean;
  team: string;
  id: string;
  disabled: boolean;
  load: (file: File, branch: string, migration?: string) => void;
  error: string;
  cancel: () => void;
}) {
  const url = snapshot
    ? "/api/teams/" + encodeURIComponent(team) + "/projects"
    : endpoint(team);
  const { data, error: unavailable } = useSWR(
    [url, id],
    async () => {
      if (!snapshot) {
        const result = await list(url);
        return result?.reviews.find((r) => r.id === id) ?? null;
      }
      const res = await fetch(url, { cache: "no-store" });
      if (!res.ok) return null;
      const result: ProjectList = await res.json();
      return result.manage
        ? (result.projects.find((p) => p.id === id && p.status === "ready") ??
            null)
        : null;
    },
    { shouldRetryOnError: false },
  );
  const [fetching, setFetching] = useState(false);
  const [message, setMessage] = useState("");
  async function start(r: Review | Project) {
    const hash = location.hash;
    setFetching(true);
    setMessage("");
    try {
      const response = snapshot
        ? await fetch(url + "?download=" + id, { cache: "no-store" })
        : await post(url, {
            action: "open",
            id,
            includeMigration: true,
          });
      if (!response.ok)
        throw Error(
          "Snapshot unavailable. Check your team access and try again.",
        );
      let image: Blob, migration: string | undefined;
      if ("scriptBytes" in r && r.scriptBytes) {
        const bundle = await response.formData();
        const snapshot = bundle.get("snapshot"),
          script = bundle.get("migration");
        if (
          !(snapshot instanceof Blob) ||
          !(script instanceof Blob) ||
          script.size !== r.scriptBytes
        )
          throw Error("Review attachment unavailable.");
        image = snapshot;
        migration = await script.text();
      } else image = await response.blob();
      const file = new File([image], r.name + ".pga");
      if ("bytes" in r && file.size !== r.bytes)
        throw Error("Snapshot size changed. Reopen the link to try again.");
      if (location.hash === hash)
        load(
          file,
          (snapshot ? "work-" : "review-") + id.slice(0, 8),
          migration,
        );
    } catch (e) {
      setMessage(e instanceof Error ? e.message : "Review unavailable");
    } finally {
      setFetching(false);
    }
  }
  return (
    <Dialog
      open
      onOpenChange={(v) => {
        if (!v && !fetching) cancel();
      }}
    >
      <DialogContent className="max-h-[90dvh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>
            {snapshot ? "Open a team snapshot" : "Review a database change"}
          </DialogTitle>
          <DialogDescription>
            Compare your changes on a private branch. Opening replaces this
            tab’s workspace and history. Save any work first.
          </DialogDescription>
        </DialogHeader>
        {unavailable || data === null ? (
          <p role="alert">
            Link unavailable. Sign in through Teams, select the right
            organization and reopen the link. Only team members with export
            access can open this link.
          </p>
        ) : data ? (
          <>
            {"bytes" in data ? (
              <div className="grid gap-2 text-sm">
                <b className="break-all">{data.name}</b>
                <span>
                  main → work-{id.slice(0, 8)} ·{" "}
                  {Math.ceil((data.bytes ?? 0) / 1024)} KiB
                </span>
                <p>
                  Opening counts as one export. Edits stay in this tab. Save a
                  .pga copy to keep them, or reopen the team snapshot to start
                  over.
                </p>
              </div>
            ) : (
              <>
                <Pins review={data} />
                <p className="text-sm">
                  We’ll verify each revision with GitHub.{" "}
                  {data.scriptBytes
                    ? "The attached SQL opens in the editor. Inspect it before testing. No SQL runs automatically."
                    : "No PR code or migrations will run."}
                </p>
              </>
            )}
            <Button disabled={disabled || fetching} onClick={() => start(data)}>
              {fetching
                ? snapshot
                  ? "Opening snapshot…"
                  : "Checking revisions…"
                : "Open private branch"}
            </Button>
          </>
        ) : (
          <p>Checking team access…</p>
        )}
        {(message || error) && <p role="alert">{message || error}</p>}
      </DialogContent>
    </Dialog>
  );
}
