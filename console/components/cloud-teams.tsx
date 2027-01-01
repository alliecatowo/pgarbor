// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import Link from "next/link";
import { useState } from "react";
import {
  Users,
  Building2,
  Inbox,
  RefreshCw,
  Download,
  Copy,
} from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import type { Review } from "./preview-reviews";
type Group = { id: string; name: string };
export type SharedProject = {
  review?: Review;
  id: string;
  name: string;
  team: string;
  owner: string;
  revision: number;
  expires: number;
};
type Member = {
  editor: string | null;
  editorExpires: number | null;
  liveName: string | null;
  liveRevision: number | null;
  id: string;
  team: string;
  teamName: string;
  orgName: string;
  manager: number;
  workProfile: number;
  person: string | null;
  accepted: number;
  owner: string;
  recipient: string;
  project: string | null;
  revision: number | null;
  expires: number | null;
};
export type Directory = {
  reviews: Review[];
  checkpoint: { id: number; created: number } | null;
  org: (Group & { ssoRule: string | null; ssoConfigured: boolean }) | null;
  teams: Group[];
  members: Member[];
};
const windows = [
  [15, "15 minutes"],
  [60, "1 hour"],
  [240, "4 hours"],
  [1440, "24 hours"],
] as const;

type Action = {
  minutes?: number;
  action: string;
  checkpoint?: number;
  rule?: string;
  target?: string;
  name?: string;
  code?: string;
  password?: string;
  revision?: number | null;
};
const url = "/api/free/teams";
export function CloudTeams({
  owner,
  project,
  disabled,
  edit,
  workplace,
  pending,
}: {
  pending: number;
  workplace: boolean;
  edit: (access: SharedProject) => Promise<void>;
  owner: string;
  project: {
    name: string;
    revision: number;
    editors?: number;
    protectedSave?: number;
  } | null;
  disabled: boolean;
}) {
  const [open, toggle] = useState(false);
  const [busy, lock] = useState(false);
  const [directory, set] = useState<Directory>();
  const [error, fail] = useState("");
  const [code, show] = useState("");
  const [copied, mark] = useState(false);
  const [tab, select] = useState<"manage" | "join">(
    workplace || pending ? "join" : "manage",
  );
  const headers = {
    "x-workspace-owner": owner,
    "content-type": "application/json",
  };
  async function sync(body?: Action) {
    if (busy) return;
    lock(true);
    fail("");
    mark(false);
    try {
      if (body) {
        const result = await fetch(url, {
          method: "POST",
          headers,
          body: JSON.stringify(body),
        });
        if (!result.ok)
          throw Error(
            result.status === 429
              ? "Wait a minute before retrying."
              : result.status === 403
                ? "Confirm your password. If you joined with GitHub, set one in Account security."
                : body.action === "require-sso" ||
                    body.action === "allow-personal"
                  ? "Refresh teams and check for personal accounts or a policy change."
                  : body.action === "invite" && directory?.org?.ssoRule
                    ? "Use a fresh code from this organization’s work profile and check team capacity."
                    : body.action === "invite"
                      ? "Check the code, team capacity and existing members. Ask for a fresh code."
                      : "This action is unavailable. Refresh Projects and check your access, project and team limits.",
          );
        if (body.action === "code") show((await result.json()).code);
        if (body.action === "copy" || body.action === "restore-checkpoint") {
          location.reload();
          return;
        }
        if (body.action === "download") {
          const link = document.createElement("a");
          link.href = URL.createObjectURL(await result.blob());
          link.download = "team-review.pga";
          link.click();
          setTimeout(() => URL.revokeObjectURL(link.href), 30000);
        }
      }
      const result = await fetch(url, { headers, cache: "no-store" });
      if (!result.ok)
        throw Error(
          "Could not load your teams. Reopen Projects and sign in again.",
        );
      set(await result.json());
    } catch (e) {
      fail(
        e instanceof Error ? e.message : "Check your connection and try again.",
      );
    } finally {
      lock(false);
    }
  }
  function entry(
    label: string,
    button: string,
    action: string,
    target?: string,
  ) {
    const invite = action === "invite";
    return (
      <form
        className="flex flex-wrap gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          const value = String(
            new FormData(event.currentTarget).get("value"),
          ).trim();
          event.currentTarget.reset();
          void sync({
            action,
            target,
            ...(invite ? { code: value } : { name: value }),
          });
        }}
      >
        <Input
          className="min-w-32 flex-1"
          aria-label={label}
          name="value"
          placeholder={label}
          required
          maxLength={invite ? 36 : 40}
          pattern={
            invite ? undefined : String.raw`[A-Za-z0-9][A-Za-z0-9 ._\-]{0,39}`
          }
          autoComplete="off"
        />
        <Button type="submit">{button}</Button>
      </form>
    );
  }
  function remove(
    label: string,
    message: string,
    target: string,
    action = "remove",
  ) {
    return (
      <Button
        variant="ghost"
        size="sm"
        className="text-red-700"
        onClick={() => {
          if (confirm(message)) void sync({ action, target });
        }}
      >
        {label}
      </Button>
    );
  }
  const people = new Map<string, Member[]>();
  for (const member of directory?.members ?? []) {
    if (!member.manager || !member.person) continue;
    const entries = people.get(member.person) ?? [];
    entries.push(member);
    people.set(member.person, entries);
  }
  const editors = directory
    ? directory.members.filter((m) => m.manager && m.editor).length
    : project?.editors;
  const protectedSave = directory
    ? directory.checkpoint
    : project?.protectedSave;
  async function enter(m: Member, review?: Review) {
    lock(true);
    fail("");
    try {
      await edit({
        id: review?.id ?? m.editor!,
        owner: m.owner,
        name: review?.name ?? m.liveName!,
        revision: review?.revision ?? m.liveRevision!,
        team: m.orgName + " / " + m.teamName,
        expires: review?.expires ?? m.editorExpires!,
        review,
      });
    } catch (e) {
      fail(
        e instanceof Error
          ? e.message
          : "Could not open the project. Refresh teams.",
      );
    } finally {
      lock(false);
    }
  }
  const org = directory?.org;
  const personal = [...people.values()].filter(([m]) => !m.workProfile).length;
  const inbox = directory?.members.filter((m) => !m.manager) ?? [];
  const waiting = directory
    ? directory.reviews.filter(
        (r) => !r.decision && inbox.some((m) => m.id === r.member),
      ).length
    : pending;
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled || busy}
        onClick={() => {
          set(undefined);
          toggle(true);
          show("");
          void sync();
        }}
      >
        <Users />
        Organizations & teams
      </Button>
      {waiting > 0 && (
        <Button
          variant="secondary"
          disabled={disabled || busy}
          onClick={() => {
            select("join");
            show("");
            toggle(true);
            void sync();
          }}
        >
          <Inbox />
          {waiting} preview {waiting === 1 ? "needs" : "previews need"} review
        </Button>
      )}
      {!!project && (!!editors || !!protectedSave) && (
        <div className="text-sm rounded-lg border border-amber-300 bg-amber-50 p-3">
          {!!editors && (
            <p>
              {editors} team {editors === 1 ? "editor has" : "editors have"}{" "}
              read access to all branches and future saves. Editors can save to
              unprotected branches.
            </p>
          )}
          {!!protectedSave && (
            <p>Protected save available in Organizations & teams → Manage.</p>
          )}
        </div>
      )}
      <Dialog open={open} onOpenChange={toggle}>
        <DialogContent className="max-h-[88dvh] overflow-y-auto sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>Organizations & teams</DialogTitle>
            <DialogDescription>
              {workplace
                ? "Accept invitations and open projects from your organization."
                : "Give a teammate a copy of one save or let them edit the live project."}
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-wrap gap-1 border-b pb-2">
            {!workplace && (
              <Button
                size="sm"
                variant={tab === "manage" ? "default" : "ghost"}
                aria-pressed={tab === "manage"}
                onClick={() => select("manage")}
              >
                <Building2 />
                Manage
              </Button>
            )}
            <Button
              size="sm"
              variant={tab === "join" ? "default" : "ghost"}
              aria-pressed={tab === "join"}
              onClick={() => select("join")}
            >
              <Inbox />
              Join & review ({inbox.length})
            </Button>
            <Button
              className="ml-auto"
              variant="outline"
              size="icon"
              aria-label="Refresh teams"
              disabled={busy}
              onClick={() => void sync()}
            >
              <RefreshCw />
            </Button>
          </div>
          {error && (
            <p className="text-sm text-red-700" role="alert">
              {error}
            </p>
          )}
          {busy && <small role="status">Updating teams…</small>}
          <fieldset
            disabled={busy}
            className="grid min-w-0 gap-4 text-sm break-words"
          >
            {directory?.checkpoint && project && tab === "manage" && (
              <section className="rounded-xl border bg-muted/30 p-3 grid gap-2">
                <strong>
                  Before shared edits ·{" "}
                  {new Date(
                    directory.checkpoint.created * 1000,
                  ).toLocaleString()}
                </strong>
                <p>
                  Protected until you decide. Restore replaces every branch,
                  including your own later work, and ends all editor access.
                  Keeping changes removes this checkpoint. Active editors can
                  keep working.
                </p>
                <div className="flex flex-wrap gap-2">
                  <Button
                    variant="outline"
                    onClick={() => {
                      if (
                        confirm(
                          "Restore the protected database and revoke all editors? This may expire the oldest save.",
                        )
                      )
                        void sync({
                          action: "restore-checkpoint",
                          revision: project.revision,
                          checkpoint: directory.checkpoint!.id,
                        });
                    }}
                  >
                    Restore and revoke
                  </Button>
                  <Button
                    variant="outline"
                    onClick={() => {
                      if (
                        confirm(
                          "Discard this protected copy and keep the current project?",
                        )
                      )
                        void sync({
                          action: "keep-changes",
                          revision: project.revision,
                          checkpoint: directory.checkpoint!.id,
                        });
                    }}
                  >
                    Keep changes
                  </Button>
                </div>
              </section>
            )}
            {directory &&
              tab === "manage" &&
              (org ? (
                <>
                  <div className="grid gap-2">
                    <div className="flex items-center justify-between gap-2">
                      <h3 className="font-semibold break-all">{org.name}</h3>
                      <small>Owner</small>
                    </div>
                    <p className="text-muted-foreground">
                      Up to five teams with ten people each. Ask your teammate
                      for a code from Join & review.
                    </p>
                    <details className="min-w-0 rounded-lg border px-3 py-2">
                      <summary className="cursor-pointer font-medium">
                        Organization SSO
                        {org.ssoRule && (
                          <span className="ml-2 rounded bg-muted px-2 py-1 text-xs">
                            Required for teams
                          </span>
                        )}
                      </summary>
                      <div className="mt-3 grid gap-2">
                        <p>
                          {org.ssoRule
                            ? "Only work profiles from this organization can join teams."
                            : "Teams accept personal accounts and this organization’s work profiles."}{" "}
                          Your owner login stays separate.
                        </p>
                        <p className="text-muted-foreground">
                          {org.ssoConfigured
                            ? "An identity provider is configured. Test sign-in before requiring SSO."
                            : "No identity provider configured. Requiring SSO blocks new teammates until setup is complete."}
                        </p>
                        {personal > 0 ? (
                          <p className="rounded bg-amber-50 p-2 text-amber-900">
                            Personal accounts ({personal}) · Review People &amp;
                            access. Remove personal memberships and pending
                            invitations before requiring SSO.
                          </p>
                        ) : (
                          <form
                            key={org.ssoRule ?? org.id}
                            className="grid gap-2"
                            onSubmit={(event) => {
                              event.preventDefault();
                              const password = String(
                                new FormData(event.currentTarget).get(
                                  "password",
                                ),
                              );
                              event.currentTarget.reset();
                              void sync({
                                action: org.ssoRule
                                  ? "allow-personal"
                                  : "require-sso",
                                target: org.id,
                                rule: org.ssoRule ?? undefined,
                                password,
                              });
                            }}
                          >
                            <label>
                              Owner password for SSO
                              <Input
                                type="password"
                                name="password"
                                autoComplete="current-password"
                                required
                                disabled={busy}
                              />
                            </label>
                            <Button
                              disabled={busy}
                              variant="outline"
                              type="submit"
                            >
                              {org.ssoRule
                                ? "Allow personal invitations"
                                : "Require SSO for teams"}
                            </Button>
                          </form>
                        )}
                      </div>
                      <p className="mt-2 text-muted-foreground">
                        Use this organization ID when registering your identity
                        provider with the operator. Only share client secrets
                        through your secret manager.
                      </p>
                      <code className="break-all select-all">{org.id}</code>
                      <Link
                        className="block underline mt-2"
                        href="/docs/platform/#organization-sign-in"
                      >
                        SSO setup guide
                      </Link>
                    </details>
                    {people.size > 0 && (
                      <details className="min-w-0 rounded-lg border px-3 py-2">
                        <summary className="cursor-pointer font-medium">
                          People & access ({people.size})
                        </summary>
                        <p className="my-2 text-xs text-muted-foreground">
                          Across all teams in {org.name}. Refresh teams to check
                          recent changes.
                        </p>
                        {Array.from(people)
                          .sort(([, a], [, b]) =>
                            a[0].recipient.localeCompare(b[0].recipient),
                          )
                          .map(([person, entries]) => (
                            <section
                              key={person}
                              className="grid min-w-0 gap-2 border-t py-3 break-all"
                            >
                              <strong>{entries[0].recipient}</strong>
                              <span className="text-xs text-muted-foreground">
                                {entries[0].workProfile
                                  ? "Work profile"
                                  : "Personal account"}
                              </span>
                              <ul className="grid gap-2 text-xs">
                                {entries.map((m) => (
                                  <li key={m.id}>
                                    <span className="font-medium">
                                      {m.teamName}
                                    </span>{" "}
                                    ·{" "}
                                    {!m.accepted
                                      ? "Invitation pending"
                                      : m.editor
                                        ? "Editor · " + m.liveName
                                        : m.project
                                          ? "Shared save " +
                                            m.revision +
                                            " · " +
                                            m.project
                                          : "Member"}
                                    {(m.editorExpires || m.expires) && (
                                      <span className="block text-muted-foreground">
                                        Until{" "}
                                        {new Date(
                                          (m.editorExpires ?? m.expires!) *
                                            1000,
                                        ).toLocaleString()}
                                      </span>
                                    )}
                                    {directory.reviews
                                      .filter((r) => r.member === m.id)
                                      .map((r) => (
                                        <span key={r.id} className="block">
                                          Review · {r.name} · r{r.revision} ·
                                          until{" "}
                                          {new Date(
                                            r.expires * 1000,
                                          ).toLocaleString()}
                                        </span>
                                      ))}
                                  </li>
                                ))}
                              </ul>
                              <div>
                                {remove(
                                  "Remove from all teams",
                                  `Remove ${entries[0].recipient} from every team in ${org.name}? This cancels invitations and ends shared saves, editor access and preview reviews, including feedback. Downloaded copies and their account remain.`,
                                  person,
                                  "remove-person",
                                )}
                              </div>
                            </section>
                          ))}
                      </details>
                    )}
                    {directory.teams.length < 5 &&
                      entry("Team name", "Create team", "team", org.id)}
                  </div>
                  {directory.teams.map((team) => (
                    <section
                      key={team.id}
                      className="rounded-xl border p-3 grid gap-3 min-w-0"
                    >
                      <div className="flex items-center justify-between">
                        <strong className="break-all">{team.name}</strong>
                        {remove(
                          "Delete team",
                          "Remove this team, its invitations and access to shared saves?",
                          team.id,
                          "delete-team",
                        )}
                      </div>
                      {entry("Teammate code", "Invite", "invite", team.id)}
                      {directory.members
                        .filter((m) => m.manager && m.team === team.id)
                        .map((m) => (
                          <div key={m.id} className="grid gap-2 border-t pt-3">
                            <div className="flex items-center justify-between gap-1 flex-wrap">
                              <b className="break-all">{m.recipient}</b>
                              <small>{m.accepted ? "Member" : "Invited"}</small>
                              {remove(
                                "Remove",
                                "Remove this person from this team? Access through other teams stays active.",
                                m.id,
                              )}
                            </div>
                            {!!m.accepted &&
                              (m.editor ? (
                                <div className="grid gap-2">
                                  <span className="break-all">
                                    Editor · {m.liveName} · until{" "}
                                    {new Date(
                                      m.editorExpires! * 1000,
                                    ).toLocaleString()}
                                  </span>
                                  <Button
                                    variant="outline"
                                    size="sm"
                                    onClick={() =>
                                      void sync({
                                        action: "end-edit",
                                        target: m.editor!,
                                      })
                                    }
                                  >
                                    Revoke editing
                                  </Button>
                                </div>
                              ) : m.project ? (
                                <div className="flex flex-wrap items-center gap-2">
                                  <span className="break-all">
                                    {m.project} · expires{" "}
                                    {new Date(
                                      m.expires! * 1000,
                                    ).toLocaleString()}
                                  </span>
                                  <Button
                                    size="sm"
                                    variant="outline"
                                    onClick={() =>
                                      void sync({
                                        action: "revoke",
                                        target: m.id,
                                      })
                                    }
                                  >
                                    Stop sharing
                                  </Button>
                                </div>
                              ) : project ? (
                                <details>
                                  <summary className="cursor-pointer font-medium break-all">
                                    Share {project.name}
                                  </summary>
                                  <p className="my-2">
                                    A shared save includes every branch and
                                    historical page. The next save ends download
                                    access. Editors can read future saves and
                                    edit unprotected branches until the
                                    deadline. Both can keep copies. Use
                                    disposable data only.
                                  </p>
                                  <form
                                    className="flex gap-2 flex-wrap"
                                    onSubmit={(event) => {
                                      event.preventDefault();
                                      const data = new FormData(
                                        event.currentTarget,
                                      );
                                      const password = String(
                                        data.get("password"),
                                      );
                                      const duration = windows.find(
                                        ([minutes]) =>
                                          minutes ===
                                          Number(data.get("minutes")),
                                      );
                                      if (!duration) return;
                                      const editing =
                                        (
                                          event.nativeEvent as SubmitEvent
                                        ).submitter?.getAttribute("value") ===
                                        "edit";
                                      const field =
                                        event.currentTarget.elements.namedItem(
                                          "password",
                                        );
                                      if (field instanceof HTMLInputElement)
                                        field.value = "";
                                      if (
                                        editing &&
                                        !confirm(
                                          "Let " +
                                            m.recipient +
                                            " edit unprotected branches of " +
                                            project.name +
                                            " and read future saves for " +
                                            duration[1] +
                                            "?",
                                        )
                                      )
                                        return;
                                      void sync({
                                        action: editing
                                          ? "edit-timed"
                                          : "share-timed",
                                        minutes: duration[0],
                                        target: m.id,
                                        revision: project.revision,
                                        password,
                                      });
                                    }}
                                  >
                                    <label className="grid w-full gap-1 text-sm">
                                      Access duration
                                      <select
                                        name="minutes"
                                        className="rounded-md border bg-background p-2"
                                        defaultValue="60"
                                      >
                                        {windows.map(([minutes, label]) => (
                                          <option key={minutes} value={minutes}>
                                            {label}
                                          </option>
                                        ))}
                                      </select>
                                    </label>
                                    <Input
                                      className="min-w-32 flex-1"
                                      type="password"
                                      aria-label="Confirm sharing password"
                                      name="password"
                                      autoComplete="current-password"
                                      placeholder="PGArbor password"
                                      required
                                    />
                                    <Button type="submit">
                                      Share this save
                                    </Button>
                                    <Button
                                      variant="outline"
                                      type="submit"
                                      value="edit"
                                    >
                                      Grant editor access
                                    </Button>
                                  </form>
                                </details>
                              ) : (
                                <small>Save your project to share it.</small>
                              ))}
                          </div>
                        ))}
                    </section>
                  ))}
                  {remove(
                    "Delete organization",
                    "Remove this organization, all work profiles, teams and access grants? Personal projects and existing copies will remain.",
                    org.id,
                    "delete-org",
                  )}
                </>
              ) : (
                <>
                  <p>
                    Create your organization to invite reviewers. You can own
                    one organization and join teams in others.
                  </p>
                  {entry(
                    "Organization name",
                    "Create organization",
                    "organization",
                  )}
                </>
              ))}
            {directory && tab === "join" && (
              <>
                <div className="rounded-xl border bg-muted/30 p-3 grid gap-2 min-w-0">
                  <strong>Request an invitation</strong>
                  <p>
                    Send your code privately to the owner. It reveals your
                    username when used and expires after 15 minutes. Generating
                    another replaces it.
                  </p>
                  {code && (
                    <div className="flex items-center gap-2">
                      <code
                        className="break-all select-all"
                        data-testid="team-code"
                      >
                        {code}
                      </code>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={async () => {
                          try {
                            await navigator.clipboard.writeText(code);
                            mark(true);
                          } catch {
                            fail("Select the code and copy it manually.");
                          }
                        }}
                      >
                        <Copy />
                        {copied ? "Copied" : "Copy"}
                      </Button>
                    </div>
                  )}
                  <Button
                    variant="outline"
                    onClick={() => void sync({ action: "code" })}
                  >
                    Generate invitation code
                  </Button>
                </div>
                {!inbox.length && (
                  <p>Refresh teams after the owner sends your invitation.</p>
                )}
                {inbox.map((m) => (
                  <section
                    key={m.id}
                    className="grid gap-2 rounded-xl border p-3 min-w-0"
                  >
                    <strong className="break-all">
                      {m.orgName} / {m.teamName}
                    </strong>
                    <span className="break-all">Owner · {m.owner}</span>
                    {directory?.reviews
                      .filter((r) => r.member === m.id)
                      .map((r) => (
                        <div
                          key={r.id}
                          className="grid gap-2 rounded-lg border bg-muted p-3 break-all"
                        >
                          <strong>
                            Preview · {r.name} · revision {r.revision}
                          </strong>
                          <small>
                            Until {new Date(r.expires * 1000).toLocaleString()}.
                            Runs use your allowance. The owner sees your
                            username, team, branch and activity.
                          </small>
                          <Button
                            disabled={busy}
                            onClick={() => void enter(m, r)}
                          >
                            Review preview
                          </Button>
                        </div>
                      ))}
                    {m.editor ? (
                      <>
                        <p className="break-all">
                          Editor · {m.liveName} · until{" "}
                          {new Date(m.editorExpires! * 1000).toLocaleString()}
                        </p>
                        <small>
                          Changes apply to {m.owner}’s project. Requests use
                          your allowance. The owner sees your username, team,
                          branch and action.
                        </small>
                        <Button onClick={() => void enter(m)}>
                          Open shared Cloud SQL
                        </Button>
                      </>
                    ) : m.project ? (
                      <>
                        <p className="break-all">
                          {m.project} · available until{" "}
                          {new Date(m.expires! * 1000).toLocaleString()}
                        </p>
                        <small>
                          Only open files from a trusted owner. Saved copies
                          stay with you after access ends.
                        </small>
                        <div className="flex flex-wrap gap-2">
                          {!workplace && !project && (
                            <Button
                              onClick={() =>
                                void sync({
                                  action: "copy",
                                  target: m.id,
                                  revision: m.revision,
                                })
                              }
                            >
                              Copy to my project
                            </Button>
                          )}
                          <Button
                            variant="outline"
                            onClick={() =>
                              void sync({
                                action: "download",
                                target: m.id,
                                revision: m.revision,
                              })
                            }
                          >
                            <Download />
                            Download save
                          </Button>
                        </div>
                      </>
                    ) : m.accepted ? (
                      <small>No active shared save.</small>
                    ) : (
                      <Button
                        onClick={() =>
                          void sync({ action: "accept", target: m.id })
                        }
                      >
                        Accept invitation
                      </Button>
                    )}
                    {remove(
                      m.accepted ? "Leave team" : "Decline",
                      "Remove this invitation or membership and end access?",
                      m.id,
                    )}
                  </section>
                ))}
              </>
            )}
          </fieldset>
        </DialogContent>
      </Dialog>
    </>
  );
}
