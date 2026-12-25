"use client";
import { BackupCoverage } from "./backup-coverage";
import type { Coverage } from "@/lib/coverage";
import ServerSql from "./server-sql";
import ActivityLog from "./activity";
import { Reviews } from "./reviews";
import useSWR, { useSWRConfig } from "swr";
import { usageKey } from "./usage";
import { useState } from "react";
import {
  ArrowUpRight,
  Database,
  Download,
  Plus,
  Copy,
  RefreshCw,
} from "lucide-react";
import { toast } from "sonner";
import { Button, buttonVariants } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";

export type Project = {
  id: string;
  name: string;
  status: "queued" | "ready" | "failed";
  template: string;
  generation: number;
  bytes: number | null;
  seconds: number;
};
export type ProjectList = {
  projects: Project[];
  manage: boolean;
  exportOnly?: boolean;
  stackPaused?: boolean;
  serverSql?: boolean;
  coverage?: Coverage;
  activation?: { enabled: boolean; slots: number; used: number };
};
export default function Projects({
  team,
  user,
  org,
}: {
  team: string;
  user: string;
  org: string;
}) {
  const { mutate: refresh } = useSWRConfig();
  const url = "/api/teams/" + encodeURIComponent(team) + "/projects";
  const [create, setCreate] = useState<Project | "new" | null>(null);
  const [saving, setSaving] = useState(false);
  const { data, error, mutate, isValidating } = useSWR<ProjectList | null>(
    [url, org, user],
    async () => {
      const response = await fetch(url, { cache: "no-store" });
      if (response.status === 404) return null;
      if (!response.ok)
        throw Error("Projects are unavailable. Check your team access.");
      return response.json();
    },
    {
      refreshInterval: (d) =>
        !d?.stackPaused && d?.projects.some((p) => p.status === "queued")
          ? 3000
          : 30000,
      shouldRetryOnError: false,
    },
  );
  async function changeSlot(enabled: boolean) {
    if (saving) return;
    setSaving(true);
    try {
      const result = await fetch(url + "/activation", {
        method: enabled ? "PUT" : "DELETE",
        headers: { "content-type": "application/json" },
      });
      if (result.ok)
        toast.success(enabled ? "Projects enabled" : "Team slot released");
      else
        toast.error(
          (await result.json().catch(() => null))?.message ??
            "Could not change project access.",
        );
      await Promise.all([
        refresh(
          (key) =>
            Array.isArray(key) &&
            key[1] === org &&
            key[2] === user &&
            typeof key[0] === "string" &&
            key[0].endsWith("/projects"),
        ),
        refresh(usageKey(org, user)),
        refresh(usageKey(org, user, "previous")),
      ]);
    } catch {
      toast.error("Could not confirm project access. Refresh before retrying.");
    } finally {
      setSaving(false);
    }
  }
  async function submit(form: FormData | Project) {
    if (saving) return;
    const source = create && create !== "new" ? create.id : undefined;
    const retry = !(form instanceof FormData);
    setSaving(true);
    try {
      const response = await fetch(url, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(
          retry
            ? { action: "retry", id: form.id, generation: form.generation }
            : {
                name: form.get("name"),
                template: source ? "copy" : form.get("template"),
                source,
              },
        ),
      });
      if (!response.ok) {
        const reason = await response.json().catch(() => null);
        toast.error(reason?.message || "Could not queue this project.");
        return;
      }
      setCreate(null);
      toast.success(retry ? "Retry queued" : "Project queued");
      await mutate();
    } catch {
      toast.error("Could not confirm the request. Refresh before retrying.");
    } finally {
      setSaving(false);
    }
  }
  if (error)
    return (
      <div role="alert">
        Projects unavailable. Check pilot access or{" "}
        <button className="underline" onClick={() => mutate()}>
          retry
        </button>
        .
      </div>
    );
  if (data === null)
    return (
      <div className="mt-3 flex flex-wrap items-center gap-2">
        <small>Project access is off for this team.</small>
        <Button
          variant="outline"
          size="sm"
          disabled={isValidating}
          onClick={() => mutate()}
        >
          <RefreshCw className={isValidating ? "animate-spin" : ""} />
          Refresh capacity
        </Button>
      </div>
    );
  if (!data) return <p>Loading team projects…</p>;
  const activation = data.activation;
  if (activation && !activation.enabled) {
    if (data.exportOnly)
      return (
        <div className="my-3 flex flex-wrap items-center gap-3 text-sm">
          Team activation is paused during export-only mode.
          <Button size="sm" variant="outline" onClick={() => mutate()}>
            <RefreshCw />
            Refresh capacity
          </Button>
        </div>
      );
    const available = activation.used < activation.slots;
    return (
      <div className="mt-4 rounded-xl border bg-muted/25 p-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <h3 className="flex items-center gap-2 text-sm font-semibold">
            <Database size={16} />
            Database projects
          </h3>
          <Badge variant="outline">
            {activation.used} / {activation.slots} team slots
          </Badge>
        </div>
        <div className="my-3 flex gap-1" aria-hidden="true">
          {Array.from({ length: activation.slots }, (_, i) => (
            <div
              key={i}
              className={
                "h-1.5 flex-1 rounded-full " +
                (i < activation.used ? "bg-emerald-600" : "bg-slate-200")
              }
            />
          ))}
        </div>
        <p className="mb-3 max-w-xl text-sm text-muted-foreground">
          {available
            ? "Use one organization slot to create up to five projects for this team. You can release the slot while the team has no projects."
            : "All team slots are in use. Release a slot from an empty team or ask your operator for more capacity."}
        </p>
        <Button
          variant={available ? "default" : "outline"}
          disabled={saving}
          onClick={() => (available ? changeSlot(true) : mutate())}
        >
          {available ? (
            <>
              <Plus />
              Enable projects
            </>
          ) : (
            <>
              <RefreshCw />
              Refresh capacity
            </>
          )}
        </Button>
      </div>
    );
  }
  const full = data.projects.length >= 5;
  const queued = data.projects.filter((p) => p.status === "queued");
  const failed = data.projects.filter((p) => p.status === "failed");
  const ready = data.projects.filter((p) => p.status === "ready");
  const storage = ready.reduce((sum, p) => sum + (p.bytes ?? 0), 0);
  const delayed = queued.some((p) => p.seconds > 120);
  return (
    <div className="mt-5 border-t pt-4">
      <div className="flex flex-wrap items-center gap-2">
        <h3 className="font-semibold">Database projects</h3>
        <Badge variant="secondary">{data.projects.length} / 5</Badge>
        <div className="grow" />
        <Button
          variant="ghost"
          size="icon-sm"
          aria-label="Refresh projects"
          onClick={() => mutate()}
        >
          <RefreshCw className={isValidating ? "animate-spin" : ""} />
        </Button>
        {data.manage && !data.exportOnly && (
          <Button disabled={full} onClick={() => setCreate("new")}>
            <Plus />
            New project
          </Button>
        )}
      </div>
      <p className="my-3 text-xs text-muted-foreground">
        Private pilot · Verified .pga snapshots for offline development. The
        browser sandbox runs separately.
      </p>
      {activation && !data.exportOnly && (
        <div className="mb-3 flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
          <Badge variant="outline">
            {activation.used} / {activation.slots} team slots
          </Badge>
          {data.projects.length === 0 ? (
            <Button
              size="sm"
              variant="outline"
              disabled={saving}
              onClick={() => changeSlot(false)}
            >
              Release empty slot
            </Button>
          ) : (
            <span>This team keeps its slot while it has projects.</span>
          )}
        </div>
      )}
      {data.projects.length > 0 && (
        <dl
          aria-label="Team project health"
          className="mb-3 grid grid-cols-2 gap-2 text-xs sm:grid-cols-4"
        >
          {[
            ["Ready", ready.length],
            ["Queued", queued.length],
            ["Failed", failed.length],
            [
              "Stored",
              (storage / 1024).toLocaleString("en-US", {
                maximumFractionDigits: 1,
              }) + " KiB",
            ],
          ].map(([label, value]) => (
            <div key={label} className="rounded-lg border bg-muted/30 p-3">
              <dt className="text-muted-foreground">{label}</dt>
              <dd className="mt-1 text-sm font-semibold tabular-nums">
                {value}
              </dd>
            </div>
          ))}
        </dl>
      )}
      {data.exportOnly && (
        <div
          role="status"
          className="mb-3 rounded-lg border bg-muted/50 p-3 text-sm"
        >
          <strong>Export-only mode</strong>
          <p>
            {data.stackPaused
              ? "Project builds and server SQL are paused for this stack."
              : "New builds and server SQL are paused for this organization. Accepted work can finish."}{" "}
            {data.manage
              ? "Download a ready snapshot or open it in your browser to keep working locally."
              : "Ask a team owner or administrator for an export."}
          </p>
        </div>
      )}
      {data.manage && data.coverage && (
        <BackupCoverage
          report={data.coverage}
          ready={ready}
          team={team}
          organization={org}
        />
      )}
      {delayed && !data.exportOnly && (
        <p
          role="status"
          className="mb-3 rounded-lg bg-amber-50 p-3 text-sm text-amber-900"
        >
          A project has waited over two minutes. Ask the operator to check the
          worker before creating another copy.
        </p>
      )}
      {data.projects.map((p) => (
        <div
          key={p.id}
          className="flex gap-3 flex-wrap items-center border-t py-3"
        >
          <Database size={16} />
          <div className="min-w-0 break-all">
            <b>{p.name}</b>
            <small>
              {p.template} ·{" "}
              {p.generation > 0 && "Retry " + p.generation + " · "}
              {p.status === "queued" ? "Waiting " : "Took "}
              {p.seconds < 1 ? "under 1s" : p.seconds + "s"}
              {p.bytes ? " · " + (p.bytes / 1024).toFixed(0) + " KiB" : ""}
            </small>
          </div>
          <Badge variant={p.status === "failed" ? "destructive" : "secondary"}>
            {p.status}
          </Badge>
          {p.status === "failed" && (
            <div className="flex flex-wrap gap-2 items-center">
              {data.manage && !data.exportOnly && p.generation < 2 ? (
                <>
                  <small>
                    Check worker access first. Uses the same project slot.
                  </small>
                  <Button
                    variant="outline"
                    disabled={saving}
                    onClick={() => void submit(p)}
                  >
                    <RefreshCw />
                    Retry build ({2 - p.generation} left)
                  </Button>
                </>
              ) : (
                <small>
                  Ask the operator to check the worker log and access grants.
                </small>
              )}
            </div>
          )}
          {p.status === "ready" && data.manage && (
            <>
              <div className="grow" />
              {data.serverSql && (
                <ServerSql team={team} project={p} org={org} user={user} />
              )}
              <a
                className={buttonVariants()}
                href={`/#snapshot=${encodeURIComponent(team)}/${p.id}`}
                target="_blank"
                rel="noopener noreferrer"
              >
                Open in SQL <ArrowUpRight />
              </a>
              {!data.exportOnly && (
                <Button
                  variant="outline"
                  disabled={full}
                  onClick={() => setCreate(p)}
                >
                  <Copy />
                  Copy
                </Button>
              )}
              {!data.exportOnly && p.template !== "copy" && (
                <Button
                  variant="outline"
                  onClick={async () => {
                    try {
                      await navigator.clipboard.writeText(
                        window.location.origin +
                          "/api/teams/" +
                          encodeURIComponent(team) +
                          "/fixtures/" +
                          p.id,
                      );
                      toast.success(
                        "Endpoint copied. Your operator must approve the GitHub workflow.",
                      );
                    } catch {
                      toast.error("Clipboard unavailable");
                    }
                  }}
                >
                  Copy CI URL
                </Button>
              )}
              <a href={url + "?download=" + p.id} download>
                <Download />
                Download
              </a>
            </>
          )}
        </div>
      ))}
      <ActivityLog projects={data.projects} team={team} user={user} org={org} />
      {data.manage && !data.exportOnly && (
        <Reviews
          team={team}
          user={user}
          org={org}
          projects={ready.filter((p) => p.template !== "copy")}
        />
      )}
      <Dialog
        open={!!create && !data.exportOnly}
        onOpenChange={(v) => {
          if (!v && !saving) setCreate(null);
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>
              {create === "new" ? "Create a project" : "Copy project"}
            </DialogTitle>
            <DialogDescription>
              {create && create !== "new"
                ? "Create an independent file from " + create.name + "."
                : "Start with a blank database or an orchard inventory sample."}{" "}
              This uses one of five pilot slots. Removal requires an operator.
            </DialogDescription>
          </DialogHeader>
          <form
            className="space-y-4"
            onSubmit={(e) => {
              e.preventDefault();
              void submit(new FormData(e.currentTarget));
            }}
          >
            <label className="block">
              Project name
              <Input name="name" required maxLength={60} autoComplete="off" />
            </label>
            {create === "new" && (
              <label className="block">
                Template
                <select name="template">
                  <option value="orchard">Orchard inventory</option>
                  <option value="blank">Blank database</option>
                </select>
              </label>
            )}
            <Button type="submit" disabled={saving}>
              Queue project
            </Button>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
