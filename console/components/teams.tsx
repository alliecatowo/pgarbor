"use client";
import { client } from "@/lib/auth-client";
import { Inbox, People, Roster } from "./membership";
import {
  Dialog,
  DialogContent,
  DialogTitle,
  DialogDescription,
  DialogHeader,
  DialogTrigger,
  DialogClose,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { toast } from "sonner";
import {
  Users,
  LogOut,
  Building2,
  Plus,
  ArrowRight,
  ExternalLink,
} from "lucide-react";
import { useState } from "react";
import Projects from "./projects";
import Sessions from "./sessions";
import Usage from "./usage";
import { OwnerPause } from "./owner-pause";
import useSWR, { useSWRConfig } from "swr";
export default function Teams({
  pilot,
  provider,
  retry,
}: {
  pilot: boolean;
  provider: "github" | "workforce" | "vercel";
  retry: boolean;
}) {
  const label = {
    github: "GitHub",
    vercel: "Vercel",
    workforce: "your organization",
  }[provider];
  const { mutate } = useSWRConfig();
  const session = client.useSession();
  const orgs = client.useListOrganizations();
  const active = client.useActiveOrganization();
  const user = session.data?.user.id;
  const access = useSWR(
    session.isPending ? null : ["directory-access", user ?? null],
    async (): Promise<{ invitationOnly: boolean; canCreate: boolean }> => {
      const result = await fetch("/api/directory/access", {
        cache: "no-store",
      });
      if (!result.ok) throw Error("Directory access unavailable");
      return result.json();
    },
  );
  const teams = useSWR(
    user && active.data?.id ? ["teams", user, active.data.id] : null,
    async ([, , id]) => {
      const res = await client.organization.listTeams({
        query: { organizationId: id },
      });
      if (res.error) throw Error(res.error.message);
      return res.data;
    },
  );
  const org = active.data?.id;
  const enrolled = useSWR(
    user && org ? ["enrolled", org, user] : null,
    async () => {
      const result = await client.organization.listUserTeams();
      if (result.error) throw Error("Teams unavailable");
      return result.data.map((t) => t.id);
    },
  );
  const role = active.data?.members.find((m) => m.userId === user)?.role;
  const admin = role === "owner" || role === "admin";
  const [busy, setBusy] = useState(false);
  const [waiting, setWaiting] = useState(false);

  async function signIn(separate: boolean) {
    // Open during the click so the browser can authorize the new tab.
    const tab = separate ? window.open("about:blank", "_blank") : null;
    if (separate && !tab) {
      toast.error("Allow a new tab for this site or sign in here.");
      return;
    }
    setBusy(true);
    try {
      if (tab) {
        tab.opener = null;
        tab.document.title = "PGArbor · Signing in";
        tab.document.body.textContent = "Opening sign-in…";
      }
      const result = await client.signIn.social({
        provider,
        callbackURL: "/console?teams=open",
        errorCallbackURL: "/console?teams=retry",
        disableRedirect: separate,
      });
      if (result.error || !result.data?.url) throw Error();
      if (tab) {
        if (tab.closed) return;
        tab.location.replace(result.data.url);
        setWaiting(true);
      }
    } catch {
      tab?.close();
      toast.error("Could not open sign-in. Try again.");
    } finally {
      setBusy(false);
    }
  }
  async function submit(
    work?: () => Promise<{ error: { message?: string } | null }>,
  ) {
    setBusy(true);
    try {
      const result = await work?.();
      if (result?.error) {
        toast.error(result.error.message || "Request failed");
        return false;
      } else {
        await Promise.all([
          orgs.refetch(),
          active.refetch(),
          teams.mutate(),
          enrolled.mutate(),
          mutate(
            (key) =>
              Array.isArray(key) &&
              key[0] === "roster" &&
              key[1] === org &&
              key[3] === user,
          ),
        ]);
        return true;
      }
    } catch {
      toast.error("Identity service unavailable. Try again.");
      return false;
    } finally {
      setBusy(false);
    }
  }
  if (session.isPending) return <p>Checking your session…</p>;
  if (!session.data)
    return (
      <section className="panel p-5 sm:p-8" aria-label="Workspace sign-in">
        <div className="mb-4 flex size-10 items-center justify-center rounded-xl bg-emerald-100 text-emerald-900">
          <Building2 />
        </div>
        <h2>Open your workspace</h2>
        <p className="mt-1 break-all text-sm font-medium text-emerald-800">
          {window.location.host}
        </p>
        <p className="my-3 max-w-lg text-sm leading-relaxed text-muted-foreground">
          Sign in to accept invitations and manage your teams.{" "}
          {pilot &&
            "Open shared database snapshots and review changes with your teammates."}
        </p>
        {access.data?.invitationOnly && (
          <p className="mb-4 text-sm">
            New accounts need an invitation or approval to create an
            organization. Sign in with the verified email your administrator
            used.
          </p>
        )}
        {retry && (
          <p
            className="mb-4 rounded-lg bg-amber-50 p-3 text-sm text-amber-950"
            role="alert"
          >
            Sign-in didn’t finish. Check that you chose the right account
            {provider === "workforce" ? " and its email is verified" : ""}, then
            try again. If this continues, contact your workspace administrator.
          </p>
        )}
        <Dialog>
          <DialogTrigger
            render={
              <Button className="max-w-full whitespace-normal h-auto py-2" />
            }
          >
            Continue with {label}
            <ArrowRight />
          </DialogTrigger>
          <DialogContent>
            <DialogHeader>
              <DialogTitle>Keep your work open?</DialogTitle>
              <DialogDescription>
                Open a new tab to keep this sandbox running. Signing in here
                clears your queries, branches and unsaved edits.
              </DialogDescription>
            </DialogHeader>
            <div className="flex flex-wrap justify-end gap-2">
              <Button
                disabled={busy}
                variant="outline"
                onClick={() => signIn(false)}
              >
                Leave and sign in
              </Button>
              <DialogClose
                render={<Button disabled={busy} onClick={() => signIn(true)} />}
              >
                <ExternalLink /> Sign in separately
              </DialogClose>
            </div>
          </DialogContent>
        </Dialog>
        {waiting && (
          <div
            className="mt-4 flex flex-wrap items-center gap-2 text-sm"
            role="status"
          >
            Finish in the new tab, then return here.
            <Button
              variant="outline"
              size="sm"
              onClick={async () => {
                await session.refetch();
                await submit();
              }}
            >
              Check sign-in
            </Button>
          </div>
        )}
      </section>
    );
  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="min-w-0 break-all">
          <p className="text-xs text-muted-foreground">
            {window.location.host}
          </p>
          <span>{session.data.user.email}</span>
        </div>
        <div className="flex flex-wrap gap-2">
          <Sessions
            key={session.data.session.id}
            sessionId={session.data.session.id}
          />
          <Button variant="outline" onClick={() => client.signOut()}>
            <LogOut />
            Sign out
          </Button>
        </div>
      </div>
      {user && (
        <Inbox
          user={user}
          verified={session.data.user.emailVerified}
          busy={busy}
          submit={submit}
        />
      )}
      <section className="panel p-5">
        <h2>
          <Building2 />
          Organizations
        </h2>
        <div className="flex flex-wrap gap-2 mt-3">
          {orgs.data?.map((o) => (
            <Button
              key={o.id}
              disabled={busy}
              variant={active.data?.id === o.id ? "default" : "outline"}
              onClick={() =>
                submit(() =>
                  client.organization.setActive({ organizationId: o.id }),
                )
              }
            >
              {o.name}
            </Button>
          ))}
        </div>
        {access.error ? (
          <Button
            variant="outline"
            className="mt-4"
            onClick={() => access.mutate()}
          >
            Retry access check
          </Button>
        ) : access.data?.canCreate ? (
          <form
            className="flex flex-wrap gap-3 mt-4 [&_input]:flex-1 [&_input]:min-w-36"
            action={async (f) => {
              const name = String(f.get("name")).trim();
              await submit(() =>
                client.organization.create({
                  name,
                  slug:
                    name.toLowerCase().replace(/[^a-z0-9]+/g, "-") +
                    "-" +
                    crypto.randomUUID().slice(0, 8),
                }),
              );
            }}
          >
            <Input
              name="name"
              aria-label="Organization name"
              required
              placeholder="Organization name"
              maxLength={60}
            />
            <Button type="submit" disabled={busy}>
              <Plus />
              Create
            </Button>
          </form>
        ) : access.data && !orgs.data?.length ? (
          <p className="mt-3 text-sm text-muted-foreground">
            Accept an invitation above to join an organization. If you’re
            missing one, ask your administrator to invite your verified email
            address.
          </p>
        ) : null}
      </section>
      {active.data && user && org && (
        <People
          key={org + ":" + user}
          user={user}
          org={org}
          name={active.data.name}
          members={active.data.members}
          admin={admin}
          busy={busy}
          submit={submit}
          teams={teams.data ?? []}
        />
      )}
      {pilot && role === "owner" && org && user && (
        <>
          <OwnerPause
            key={org + ":" + user}
            org={org}
            name={active.data?.name ?? org}
            user={user}
          />
          <Usage key={org} org={org} user={user} />
        </>
      )}
      {active.data && (
        <section className="panel p-5">
          <h2>
            <Users />
            {active.data.name}
          </h2>
          {role === "owner" && org && (
            <small className="break-all">Organization ID · {org}</small>
          )}
          {teams.error || enrolled.error ? (
            <p role="alert">Could not load team memberships.</p>
          ) : null}
          {teams.data?.map((team) => (
            <div
              key={team.id}
              role="group"
              aria-label={team.name + " team"}
              className="py-3 border-b"
            >
              <div className="flex flex-wrap justify-between items-center">
                <div className="min-w-0 break-all">
                  <b>{team.name}</b>
                  {admin && <small>Team ID · {team.id}</small>}
                </div>
                {admin &&
                  user &&
                  org &&
                  enrolled.data &&
                  !enrolled.data.includes(team.id) && (
                    <Button
                      disabled={busy}
                      variant="outline"
                      onClick={() =>
                        submit(() =>
                          client.organization.addTeamMember({
                            teamId: team.id,
                            userId: user,
                            organizationId: org,
                          }),
                        )
                      }
                    >
                      Join team
                    </Button>
                  )}
              </div>
              {user && org && enrolled.data?.includes(team.id) && (
                <Roster
                  team={team}
                  org={org}
                  user={user}
                  admin={admin}
                  busy={busy}
                  submit={submit}
                  members={active.data!.members}
                />
              )}
              {pilot && user && org && enrolled.data?.includes(team.id) && (
                <Projects key={team.id} team={team.id} org={org} user={user} />
              )}
            </div>
          ))}
          {admin && (
            <form
              className="flex flex-wrap gap-3 mt-4 [&_input]:flex-1 [&_input]:min-w-36"
              action={async (f) => {
                await submit(() =>
                  client.organization.createTeam({
                    name: String(f.get("name")).trim(),
                    organizationId: active.data!.id,
                  }),
                );
              }}
            >
              <Input
                required
                name="name"
                aria-label="Team name"
                placeholder="Team name"
                maxLength={60}
              />
              <Button type="submit" disabled={busy}>
                <Plus />
                Add team
              </Button>
            </form>
          )}
        </section>
      )}
    </div>
  );
}
