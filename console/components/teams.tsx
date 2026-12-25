"use client";
import { createAuthClient } from "better-auth/react";
import { organizationClient } from "better-auth/client/plugins";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { toast } from "sonner";
import { Users, LogOut, Building2, Plus } from "lucide-react";
import { useState } from "react";
import useSWR from "swr";
const client = createAuthClient({
  plugins: [organizationClient({ teams: { enabled: true } })],
});
export default function Teams() {
  const session = client.useSession();
  const orgs = client.useListOrganizations();
  const active = client.useActiveOrganization();
  const teams = useSWR(active.data?.id, async (id) => {
    const res = await client.organization.listTeams({
      query: { organizationId: id },
    });
    if (res.error) throw Error(res.error.message);
    return res.data;
  });
  const [busy, setBusy] = useState(false);
  async function submit(
    work: () => Promise<{ error: { message?: string } | null }>,
  ) {
    setBusy(true);
    try {
      const result = await work();
      if (result.error) toast.error(result.error.message || "Request failed");
      else {
        await Promise.all([orgs.refetch(), active.refetch(), teams.mutate()]);
      }
    } catch {
      toast.error("Identity service unavailable. Try again.");
    } finally {
      setBusy(false);
    }
  }
  if (session.isPending) return <p>Checking your session…</p>;
  if (!session.data)
    return (
      <Button onClick={() => client.signIn.social({ provider: "github" })}>
        Continue with GitHub
      </Button>
    );
  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between">
        <span>{session.data.user.email}</span>
        <Button variant="outline" onClick={() => client.signOut()}>
          <LogOut />
          Sign out
        </Button>
      </div>
      <section className="panel p-5">
        <h2>
          <Building2 />
          Organizations
        </h2>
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
        <form
          className="flex gap-3 mt-4"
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
      {active.data && (
        <section className="panel p-5">
          <h2>
            <Users />
            {active.data.name}
          </h2>
          {teams.data?.map((team) => (
            <p key={team.id} className="py-2 border-b">
              {team.name}
            </p>
          ))}
          <form
            className="flex gap-3 mt-4"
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
          <h3 className="my-4">Members</h3>
          {active.data.members.map((m) => (
            <div key={m.id} className="flex justify-between">
              <span>{m.user.name}</span>
              {m.role}
            </div>
          ))}
        </section>
      )}
    </div>
  );
}
