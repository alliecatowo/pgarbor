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
import { Users, LogOut, Building2, Plus } from "lucide-react";
import { useState } from "react";
import Projects from "./projects";
import Usage from "./usage";
import useSWR, { useSWRConfig } from "swr";
export default function Teams({ pilot }: { pilot: boolean }) {
  const { mutate } = useSWRConfig();
  const session = client.useSession();
  const orgs = client.useListOrganizations();
  const active = client.useActiveOrganization();
  const user = session.data?.user.id;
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
      <Dialog>
        <DialogTrigger render={<Button />}>Continue with GitHub</DialogTrigger>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Leave this sandbox?</DialogTitle>
            <DialogDescription>
              GitHub sign-in will clear your queries, branches and edits in this
              tab. To keep this session, open the console in a new tab and sign
              in there.
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-wrap justify-end gap-2">
            <DialogClose render={<Button variant="outline" />}>
              Stay here
            </DialogClose>
            <Button
              disabled={busy}
              onClick={async () => {
                setBusy(true);
                try {
                  const result = await client.signIn.social({
                    provider: "github",
                  });
                  if (result.error) toast.error("GitHub sign-in unavailable");
                } catch {
                  toast.error("Could not reach GitHub sign-in");
                } finally {
                  setBusy(false);
                }
              }}
            >
              Leave and sign in
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    );
  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between">
        <span className="break-all">{session.data.user.email}</span>
        <Button variant="outline" onClick={() => client.signOut()}>
          <LogOut />
          Sign out
        </Button>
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
        <Usage key={org} org={org} user={user} />
      )}
      {active.data && (
        <section className="panel p-5">
          <h2>
            <Users />
            {active.data.name}
          </h2>
          {teams.error || enrolled.error ? (
            <p role="alert">Could not load team memberships.</p>
          ) : null}
          {teams.data?.map((team) => (
            <div key={team.id} className="py-3 border-b">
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
