// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import useSWR from "swr";
import { Check, Mail, RefreshCw, UserPlus, Users } from "lucide-react";
import { toast } from "sonner";
import { client } from "@/lib/auth-client";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogHeader,
  DialogTitle,
  DialogDescription,
  DialogContent,
} from "./ui/dialog";

type Submit = (
  work?: () => Promise<{ error: { message?: string } | null }>,
) => Promise<boolean>;
type Actions = { busy: boolean; submit: Submit };
type Member = {
  id: string;
  role: string;
  userId: string;
  user: { email: string; name: string };
};
type Scope = Actions & { org: string; user: string; members: Member[] };
const api = client.organization;
const live = (inv: { status: string; expiresAt: Date | string }) =>
  inv.status === "pending" && new Date(inv.expiresAt).getTime() > Date.now();
const refresh = { refreshInterval: 30000, shouldRetryOnError: false };

function InvitationDetails({
  id,
  user,
  busy,
  accept,
}: {
  id: string;
  user: string;
  busy: boolean;
  accept: () => Promise<void>;
}) {
  const [open, setOpen] = useState(false);
  const { data, error, isValidating } = useSWR(
    open ? ["invitation", user, id] : null,
    async () => {
      const res = await api.getInvitation({ query: { id } });
      if (res.error) throw Error();
      return res.data;
    },
    { shouldRetryOnError: false, dedupingInterval: 0 },
  );
  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <Button disabled={busy} onClick={() => setOpen(true)}>
        Review invitation
      </Button>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>
            Join {data?.organizationName ?? "organization"}?
          </DialogTitle>
          <DialogDescription>
            Check who invited you. Joining shares your name and email with the
            organization.
          </DialogDescription>
        </DialogHeader>
        {error ? (
          <p role="alert">Invitation unavailable. Refresh your inbox.</p>
        ) : isValidating || !data ? (
          <p>Checking invitation…</p>
        ) : (
          <>
            <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-sm">
              <dt>Invited by</dt>
              <dd className="break-all">{data.inviterEmail}</dd>
              <dt>Organization</dt>
              <dd className="break-all">{data.organizationSlug}</dd>
              <dt>Role</dt>
              <dd>{data.role}</dd>
            </dl>
            <Button
              disabled={busy}
              onClick={async () => {
                await accept();
                setOpen(false);
              }}
            >
              <Check />
              Accept invitation
            </Button>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}
export function Inbox({
  user,
  verified,
  busy,
  submit,
}: Actions & { user: string; verified: boolean }) {
  const { data, error, mutate, isValidating } = useSWR(
    verified ? ["invites", user] : null,
    async () => {
      const res = await api.listUserInvitations();
      if (res.error) throw Error();
      return res.data.filter(live);
    },
    refresh,
  );
  if (!verified)
    return <p>Verify your sign-in email to view organization invitations.</p>;
  return (
    <section aria-label="Invitations" className="panel p-4 space-y-3">
      <div className="flex items-center gap-2">
        <Mail size={16} />
        <h3 className="font-semibold">Invitations</h3>
        <Badge variant="secondary">{data?.length ?? "…"}</Badge>
        <Button
          className="ml-auto"
          size="icon-sm"
          variant="ghost"
          aria-label="Refresh invitations"
          onClick={() => mutate()}
        >
          <RefreshCw className={isValidating ? "animate-spin" : ""} />
        </Button>
      </div>
      {error ? (
        <p role="alert">Could not load invitations.</p>
      ) : data?.length === 0 ? (
        <small>Invitations to your verified email appear here.</small>
      ) : (
        data?.map((inv) => {
          async function respond(accept: boolean) {
            const invitationId = inv.id;
            if (
              await submit(() =>
                accept
                  ? api.acceptInvitation({ invitationId })
                  : api.rejectInvitation({ invitationId }),
              )
            ) {
              toast.success(
                accept
                  ? "Joined " + inv.organizationName
                  : "Invitation declined",
              );
            }
            await mutate();
          }
          return (
            <div
              key={inv.id}
              className="border-t pt-3 flex items-center flex-wrap gap-2"
            >
              <div className="grow min-w-0 break-all">
                <b>{inv.organizationName}</b>
                <small>
                  {inv.role} · Expires{" "}
                  {new Date(inv.expiresAt).toLocaleString()}
                </small>
              </div>
              <Button
                variant="outline"
                disabled={busy}
                onClick={() => respond(false)}
              >
                Decline
              </Button>
              <InvitationDetails
                user={user}
                id={inv.id}
                busy={busy}
                accept={() => respond(true)}
              />
            </div>
          );
        })
      )}
    </section>
  );
}

export function People({
  name,
  org,
  user,
  members,
  admin,
  teams,
  busy,
  submit,
}: Scope & {
  name: string;
  admin: boolean;
  teams: { id: string; name: string }[];
}) {
  const [invite, setInvite] = useState(false);
  const [remove, setRemove] = useState<Member | null>(null);
  const { data, error, mutate } = useSWR(
    admin ? ["outgoing", org, user] : null,
    async () => {
      const res = await api.listInvitations({ query: { organizationId: org } });
      if (res.error) throw Error();
      return res.data.filter(live);
    },
    refresh,
  );
  const owner = members.some((m) => m.userId === user && m.role === "owner");
  return (
    <section className="panel p-5 space-y-3" aria-label="Organization members">
      <div className="flex gap-2 flex-wrap items-center">
        <Users size={17} />
        <h3 className="font-semibold break-all">{name} · People</h3>
        <Button
          variant="ghost"
          size="icon-sm"
          disabled={busy}
          aria-label="Refresh directory"
          onClick={async () => {
            await submit();
            if (admin) await mutate();
          }}
        >
          <RefreshCw />
        </Button>
        <Badge variant="secondary">{members.length} / 5</Badge>
        {admin && (
          <Button
            className="ml-auto"
            disabled={busy || members.length >= 5}
            onClick={() => setInvite(true)}
          >
            <UserPlus />
            Invite member
          </Button>
        )}
      </div>
      {members.map((m) => (
        <div
          key={m.id}
          className="flex gap-2 items-center flex-wrap border-t pt-3"
        >
          <span
            aria-hidden
            className="rounded-full bg-emerald-50 text-emerald-900 text-sm font-semibold size-8 grid place-items-center"
          >
            {m.user.name.slice(0, 1).toUpperCase()}
          </span>
          <div className="grow min-w-0 break-all">
            <b>
              {m.user.name}
              {m.userId === user ? " (you)" : ""}
            </b>
            <small>{m.user.email}</small>
          </div>
          <Badge variant="outline">{m.role}</Badge>
          {admin &&
            m.userId !== user &&
            (m.role === "member" || (owner && m.role === "admin")) && (
              <Button
                disabled={busy}
                variant="ghost"
                aria-label={"Remove " + m.user.email + " from organization"}
                onClick={() => setRemove(m)}
              >
                Remove
              </Button>
            )}
        </div>
      ))}
      {admin && error && <p role="alert">Pending invitations unavailable.</p>}
      {admin &&
        data?.map((inv) => (
          <div
            key={inv.id}
            className="border-t pt-3 flex items-center flex-wrap gap-2"
          >
            <div className="grow min-w-0 break-all">
              <b>{inv.email}</b>
              <small>
                Pending · {inv.role} ·{" "}
                {teams.find((t) => t.id === inv.teamId)?.name || "Organization"}{" "}
                · Expires {new Date(inv.expiresAt).toLocaleString()}
              </small>
            </div>
            <Button
              variant="outline"
              disabled={busy}
              onClick={async () => {
                await submit(() =>
                  api.cancelInvitation({ invitationId: inv.id }),
                );
                await mutate();
              }}
            >
              Cancel invitation
            </Button>
          </div>
        ))}
      <Dialog open={invite && admin} onOpenChange={setInvite}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Invite a teammate to {name}</DialogTitle>
            <DialogDescription>
              Use their verified GitHub sign-in email. They’ll see the
              invitation in Teams for 48 hours. No email is sent.
            </DialogDescription>
          </DialogHeader>
          <form
            className="space-y-4"
            onSubmit={async (e) => {
              e.preventDefault();
              const form = new FormData(e.currentTarget);
              const email = String(form.get("email")).trim();
              const teamId = String(form.get("team") || "") || undefined;
              const role =
                owner && form.get("role") === "admin" ? "admin" : "member";
              if (
                await submit(() =>
                  api.inviteMember({
                    organizationId: org,
                    email,
                    teamId,
                    role,
                  }),
                )
              ) {
                setInvite(false);
                toast.success("Invitation available in Teams");
                await mutate();
              }
            }}
          >
            <label className="block">
              Email address
              <Input name="email" type="email" required maxLength={254} />
            </label>
            <label className="block">
              Team
              <select name="team">
                <option value="">Organization only</option>
                {teams.map((t) => (
                  <option key={t.id} value={t.id}>
                    {t.name}
                  </option>
                ))}
              </select>
            </label>
            <label className="block">
              Organization role
              <select name="role">
                <option value="member">Member</option>
                {owner && <option value="admin">Admin</option>}
              </select>
            </label>
            <p className="text-sm text-muted-foreground">
              Members can view team project status. Admins can manage people,
              join teams and export project data.
            </p>
            <Button type="submit" disabled={busy}>
              Create invitation
            </Button>
          </form>
        </DialogContent>
      </Dialog>
      <Dialog
        open={!!remove && admin}
        onOpenChange={(v) => {
          if (!v) setRemove(null);
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Remove access to {name}?</DialogTitle>
            <DialogDescription>
              {remove?.user.email} will lose access to this organization and its
              teams. Local copies stay on their device.
            </DialogDescription>
          </DialogHeader>
          <Button
            variant="destructive"
            disabled={busy}
            onClick={async () => {
              if (
                remove &&
                (await submit(() =>
                  api.removeMember({
                    organizationId: org,
                    memberIdOrEmail: remove.id,
                  }),
                ))
              )
                setRemove(null);
            }}
          >
            Remove from organization
          </Button>
        </DialogContent>
      </Dialog>
    </section>
  );
}

export function Roster({
  org,
  team,
  user,
  members,
  busy,
  submit,
  admin,
}: Scope & { team: { id: string; name: string }; admin: boolean }) {
  const [expanded, setExpanded] = useState(false);
  const { data, error } = useSWR(
    expanded ? ["roster", org, team.id, user] : null,
    async () => {
      const res = await api.listTeamMembers({ query: { teamId: team.id } });
      if (res.error) throw Error();
      return res.data.map((m) => m.userId);
    },
    refresh,
  );
  const [remove, setRemove] = useState<Member | null>(null);
  const available = members.filter((m) => !data?.includes(m.userId));
  return (
    <details
      className="mt-2 text-sm"
      onToggle={(e) => setExpanded(e.currentTarget.open)}
    >
      <summary>
        {team.name} members{data ? " · " + data.length : ""}
      </summary>
      {error ? (
        <small>Team roster unavailable. Refresh your membership.</small>
      ) : !data ? (
        <small>Loading roster…</small>
      ) : (
        <>
          {members
            .filter((m) => data.includes(m.userId))
            .map((m) => (
              <div
                className="flex items-center gap-2 flex-wrap mt-2"
                key={m.id}
              >
                <span className="grow break-all">{m.user.email}</span>
                {admin && m.userId !== user && m.role !== "owner" && (
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={busy}
                    aria-label={"Remove " + m.user.email + " from " + team.name}
                    onClick={() => setRemove(m)}
                  >
                    Remove
                  </Button>
                )}
              </div>
            ))}
          {admin && available.length > 0 && (
            <form
              className="flex flex-wrap items-center gap-2 mt-3"
              onSubmit={async (e) => {
                e.preventDefault();
                const userId = String(
                  new FormData(e.currentTarget).get("person"),
                );
                await submit(() =>
                  api.addTeamMember({
                    teamId: team.id,
                    organizationId: org,
                    userId,
                  }),
                );
              }}
            >
              <select
                name="person"
                aria-label={"Add to " + team.name}
                className="min-w-0 flex-1"
                required
                defaultValue=""
              >
                <option value="" disabled>
                  Choose a member
                </option>
                {available.map((m) => (
                  <option key={m.id} value={m.userId}>
                    {m.user.email}
                  </option>
                ))}
              </select>
              <Button type="submit" disabled={busy}>
                Add to team
              </Button>
            </form>
          )}
          <Dialog
            open={!!remove && admin}
            onOpenChange={(v) => {
              if (!v) setRemove(null);
            }}
          >
            <DialogContent>
              <DialogHeader>
                <DialogTitle>Remove from {team.name}?</DialogTitle>
                <DialogDescription>
                  {remove?.user.email} stays in the organization. Admins can
                  rejoin teams.
                </DialogDescription>
              </DialogHeader>
              <Button
                variant="destructive"
                disabled={busy}
                onClick={async () => {
                  if (
                    remove &&
                    (await submit(() =>
                      api.removeTeamMember({
                        organizationId: org,
                        teamId: team.id,
                        userId: remove.userId,
                      }),
                    ))
                  )
                    setRemove(null);
                }}
              >
                Remove from team
              </Button>
            </DialogContent>
          </Dialog>
        </>
      )}
    </details>
  );
}
