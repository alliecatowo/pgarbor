"use client";
import { Reviews } from "./reviews";
import useSWR from "swr";
import { useState } from "react";
import { Database, Download, Plus, Copy, RefreshCw } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";

type Project = {
  id: string;
  name: string;
  status: "queued" | "ready" | "failed";
  template: string;
  bytes: number | null;
  seconds: number;
};
type Data = {
  projects: Project[];
  manage: boolean;
  events: {
    project: string;
    action: string;
    at: string;
    github_run: string | null;
  }[];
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
  const url = "/api/teams/" + encodeURIComponent(team) + "/projects";
  const [create, setCreate] = useState<Project | "new" | null>(null);
  const [saving, setSaving] = useState(false);
  const { data, error, mutate, isValidating } = useSWR<Data | null>(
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
        d?.projects.some((p) => p.status === "queued") ? 3000 : 30000,
      shouldRetryOnError: false,
    },
  );
  async function submit(form: FormData) {
    if (!create || saving) return;
    const source = create === "new" ? undefined : create.id;
    setSaving(true);
    try {
      const response = await fetch(url, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          name: form.get("name"),
          template: source ? "copy" : form.get("template"),
          source,
        }),
      });
      if (!response.ok) {
        const reason = await response.json().catch(() => null);
        toast.error(reason?.message || "Could not queue this project.");
        return;
      }
      setCreate(null);
      toast.success("Project queued");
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
  if (data === null) return <small>Project access is off for this team.</small>;
  if (!data) return <p>Loading team projects…</p>;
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
        {data.manage && (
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
      {delayed && (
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
              {p.template} · {p.status === "queued" ? "Waiting " : "Took "}
              {p.seconds < 1 ? "under 1s" : p.seconds + "s"}
              {p.bytes ? " · " + (p.bytes / 1024).toFixed(0) + " KiB" : ""}
            </small>
          </div>
          <Badge variant={p.status === "failed" ? "destructive" : "secondary"}>
            {p.status}
          </Badge>
          {p.status === "failed" && (
            <small>
              Ask the operator to check the worker log and access grants.
            </small>
          )}
          {p.status === "ready" && data.manage && (
            <>
              <div className="grow" />
              <Button
                variant="outline"
                disabled={full}
                onClick={() => setCreate(p)}
              >
                <Copy />
                Copy
              </Button>
              {p.template !== "copy" && (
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
      {data.events.length > 0 && (
        <details className="pt-3 border-t">
          <summary>Recent activity</summary>
          {data.events.map((e, i) => (
            <div key={i} className="flex flex-wrap gap-3 mt-2 text-sm">
              <span>{data.projects.find((p) => p.id === e.project)?.name}</span>
              <b>
                {e.github_run
                  ? "GitHub export · run #" + e.github_run
                  : e.action}
              </b>
              <small>{new Date(e.at).toLocaleString()}</small>
            </div>
          ))}
        </details>
      )}
      {data.manage && (
        <Reviews
          team={team}
          user={user}
          org={org}
          projects={ready.filter((p) => p.template !== "copy")}
        />
      )}
      <Dialog
        open={!!create}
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
