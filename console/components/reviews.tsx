"use client";
import { parsePulls, reviewMarkdown } from "./review-handoff";
import { digest, PinLinks, type ReviewOrigin } from "./review-origin";
import { useState, useSyncExternalStore } from "react";
import { GitPullRequest, Link2, ArrowUpRight, Copy, X } from "lucide-react";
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
  pins: ReviewOrigin["pins"];
};
type List = {
  appRepositories: string[];
  migrationSources?: { repository: string; path: string }[];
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
  const matched = review.pins.find((p) => p.migration);
  return (
    <div className="grid min-w-0 gap-1 text-sm">
      <b className="break-all">{review.name}</b>
      {review.scriptBytes && (
        <div className="grid min-w-0 gap-1 rounded-lg border p-2 text-xs">
          <span>
            {matched ? "SQL matched at creation" : "Uploaded SQL · Unverified"}{" "}
            · {review.scriptBytes.toLocaleString()} bytes
          </span>
          {matched?.migration && (
            <>
              <a
                className="break-all font-mono underline"
                href={
                  "https://github.com/" +
                  matched.repository +
                  "/blob/" +
                  matched.sha +
                  "/" +
                  matched.migration.path
                }
                target="_blank"
                rel="noreferrer"
              >
                {matched.repository}#{matched.number} · {matched.migration.path}
              </a>
              <details>
                <summary>SQL checksum</summary>
                <code className="break-all">
                  SHA-256 {matched.migration.sqlSha256}
                </code>
              </details>
            </>
          )}
        </div>
      )}
      <PinLinks pins={review.pins} />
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
  const [refs, setRefs] = useState("");
  const [source, setSource] = useState("");
  const { pulls, error: inputError } = parsePulls(
    refs,
    data?.repositories ?? [],
  );
  const invalid = !!inputError || !pulls.length;
  const choices = Array.from(
    new Set(
      pulls.flatMap((ref) =>
        (data?.migrationSources ?? [])
          .filter((item) => ref.split("#")[0] === item.repository)
          .map((item) => ref + ":" + item.path),
      ),
    ),
  );
  const stale = !!source && !choices.includes(source);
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
          migration = new TextDecoder("utf-8", {
            fatal: true,
            ignoreBOM: !!source,
          }).decode(await file.arrayBuffer());
        } catch {
          throw Error("Choose a UTF-8 SQL file.");
        }
        await post(url, { ...body, migration });
      } else await post(url, body);
      if (form) {
        form.reset();
        setRefs("");
        setSource("");
      }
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
          className="grid min-w-0 gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            if (busy || invalid || stale) return;
            const form = e.currentTarget,
              values = new FormData(form);
            void submit(
              {
                action: "create",
                id: values.get("id"),
                refs: pulls,
                migrationSource: source || undefined,
              },
              form,
              values.get("migration") as File,
            );
          }}
        >
          <select aria-label="Review snapshot" name="id" disabled={busy}>
            {projects.map((p) => (
              <option key={p.id} value={p.id}>
                {p.name}
              </option>
            ))}
          </select>
          <label className="grid gap-1 text-sm">
            Pull requests
            <textarea
              aria-label="Pull requests"
              aria-invalid={!!inputError}
              aria-describedby="pull-help pull-status"
              className="min-w-0 w-full resize-y rounded-lg border bg-background p-2 font-mono text-sm aria-invalid:border-destructive"
              rows={3}
              spellCheck={false}
              autoCapitalize="none"
              value={refs}
              disabled={busy}
              onChange={(e) => setRefs(e.target.value)}
              required
              placeholder={data.repositories[0] + "#123"}
            />
          </label>
          <small id="pull-help">
            Paste GitHub PR links or owner/repo#number. Separate with spaces,
            commas or new lines.
          </small>
          <small
            id="pull-status"
            role="status"
            className={
              inputError ? "text-destructive" : "text-muted-foreground"
            }
          >
            {inputError ||
              pulls.length + " / 5 selected · Heads checked on creation"}
          </small>
          {!invalid && (
            <ul
              aria-label="Selected pull requests"
              className="flex flex-wrap gap-1"
            >
              {pulls.map((ref) => (
                <li
                  key={ref}
                  className="flex min-w-0 items-center gap-1 rounded-lg bg-muted pl-2 text-xs"
                >
                  <span className="break-all font-mono">{ref}</span>
                  <Button
                    type="button"
                    size="icon-sm"
                    variant="ghost"
                    disabled={busy}
                    aria-label={"Remove " + ref}
                    onClick={() =>
                      setRefs(pulls.filter((value) => value !== ref).join("\n"))
                    }
                  >
                    <X />
                  </Button>
                </li>
              ))}
            </ul>
          )}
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
          <details className="min-w-0 text-sm">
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
            {(choices.length > 0 || stale) && (
              <label className="mt-3 grid min-w-0 gap-1">
                Verify SQL against
                <select
                  className="min-w-0 w-full rounded-lg border p-2"
                  disabled={busy}
                  value={source}
                  onChange={(e) => setSource(e.target.value)}
                >
                  <option value="">Upload only · Unverified</option>
                  {stale && (
                    <option value={source} disabled>
                      Choose a new source
                    </option>
                  )}
                  {choices.map((value) => (
                    <option key={value} value={value}>
                      {value}
                    </option>
                  ))}
                </select>
                <small>
                  {stale
                    ? "The selected source is no longer available. Choose again."
                    : "The file must match the pinned commit byte for byte, including line endings."}
                </small>
              </label>
            )}
          </details>
          <Button type="submit" disabled={busy || stale || invalid}>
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
          <article
            className="min-w-0 rounded-lg border p-3 space-y-3"
            key={r.id}
          >
            <Pins review={r} />
            <p className="text-xs text-muted-foreground">
              Markdown includes private repository links, commits and expiry.
              Share only with authorized reviewers.
            </p>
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
                variant="outline"
                onClick={async () => {
                  try {
                    await navigator.clipboard.writeText(
                      reviewMarkdown(location.origin + path, r),
                    );
                    toast.success("Review Markdown copied");
                  } catch {
                    toast.error("Clipboard unavailable");
                  }
                }}
              >
                <Copy />
                Copy Markdown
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
  load: (file: File, branch: string, origin?: ReviewOrigin) => void;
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
  load: (file: File, branch: string, origin?: ReviewOrigin) => void;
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
      let image: Blob,
        migration: string | undefined,
        attachmentSha256: string | null = null;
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
        const verified = r.pins.find((p) => p.migration)?.migration;
        const bytes = await script.arrayBuffer();
        attachmentSha256 = await digest(bytes);
        if (verified && attachmentSha256 !== verified.sqlSha256)
          throw Error("SQL checksum changed. Reopen the review.");
        image = snapshot;
        migration = new TextDecoder("utf-8", {
          fatal: true,
          ignoreBOM: true,
        }).decode(bytes);
      } else image = await response.blob();
      const file = new File([image], r.name + ".pga");
      if ("bytes" in r && file.size !== r.bytes)
        throw Error("Snapshot size changed. Reopen the link to try again.");
      const origin =
        "pins" in r
          ? {
              pins: r.pins,
              snapshotSha256: await digest(await image.arrayBuffer()),
              attachmentSha256,
              migration,
            }
          : undefined;
      if (location.hash === hash)
        load(file, (snapshot ? "work-" : "review-") + id.slice(0, 8), origin);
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
