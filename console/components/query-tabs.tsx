// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import type { Starter } from "@/lib/starters";
import { useEffect, useState, useRef } from "react";
import { Copy, Download, Plus, X } from "lucide-react";
import type { Result } from "./result-view";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

const starter =
  "SELECT table_name FROM information_schema.tables\nWHERE table_schema = 'public' ORDER BY table_name;";
const maxTabs = 8,
  maxBytes = 1048576;
const format = "pgarbor-query-tabs-v1";
type Draft = { branch: string; text: string };
const empty = {
  results: [] as Result[],
  index: 0,
  status: "",
  error: "",
  sample: "",
  requestId: "",
};
const fresh = (id: number, draft: Draft) => ({ id, ...draft, ...empty });
type Tab = ReturnType<typeof fresh>;
export function useQueryTabs(branch: string, template?: Starter) {
  const [initial] = useState(() =>
    template
      ? [
          fresh(1, { branch, text: template.query }),
          fresh(2, { branch, text: template.change + "\n\n" + template.query }),
          fresh(3, { branch: "main", text: template.query }),
        ]
      : [fresh(1, { branch, text: starter })],
  );
  const [tabs, set] = useState(initial);
  const personal = ({ id, text }: Tab) =>
    text.trim() !== "" && text !== starter && text !== initial[id - 1]?.text;
  const showGuide =
    !!template &&
    initial.every((draft, i) => {
      const tab = tabs[i];
      return (
        tab?.id === draft.id &&
        tab.text === draft.text &&
        tab.branch === draft.branch
      );
    });
  const [active, activate] = useState(1);
  const next = useRef(tabs.length + 1);
  const current = tabs.find((tab) => tab.id === active) ?? tabs[0];
  const pending = tabs.some(personal);
  useEffect(() => {
    if (!pending) return;
    function leave(event: BeforeUnloadEvent) {
      event.preventDefault();
      event.returnValue = true;
    }
    window.addEventListener("beforeunload", leave);
    return () => window.removeEventListener("beforeunload", leave);
  }, [pending]);
  function update(changes: Partial<Omit<Tab, "id">>) {
    set((all) =>
      all.map((tab) => (tab.id === active ? { ...tab, ...changes } : tab)),
    );
  }
  function add(text = "") {
    if (tabs.length >= maxTabs) return;
    const tab = fresh(next.current++, { branch: current.branch, text });
    set((all) => [...all, tab]);
    activate(tab.id);
  }
  function close() {
    if (
      personal(current) &&
      !confirm(
        "Close this query tab? Its draft and results will leave this workspace.",
      )
    )
      return;
    const remaining = tabs.filter((t) => t.id !== active);
    if (!remaining.length)
      remaining.push(
        fresh(next.current++, { text: "", branch: current.branch }),
      );
    set(remaining);
    activate(
      remaining[Math.min(tabs.indexOf(current), remaining.length - 1)].id,
    );
  }
  function restore(drafts: Draft[], index: number) {
    const restored = drafts.map((draft) => fresh(next.current++, draft));
    set(restored);
    activate(restored[index].id);
  }
  function invalidateOthers() {
    set((all) =>
      all.map((tab) =>
        tab.id === active
          ? tab
          : {
              ...tab,
              ...empty,
              status: tab.results.length
                ? "Database changed. Run again to refresh results."
                : "",
            },
      ),
    );
  }
  return {
    tabs,
    showGuide,
    current,
    activate,
    add,
    close,
    update,
    restore,
    invalidateOthers,
    full: tabs.length >= maxTabs,
  };
}

type Workspace = ReturnType<typeof useQueryTabs>;
export default function QueryTabs({
  workspace,
  branches,
  busy,
  name,
}: {
  workspace: Workspace;
  branches: string[];
  busy: boolean;
  name: string;
}) {
  const { tabs, current, activate, add, full, close, restore } = workspace;
  const [message, report] = useState("");
  const [loading, read] = useState(false);
  const [pending, stage] = useState<{ drafts: Draft[]; active: number }>();
  function download() {
    report("");
    const body = new Blob(
      [
        JSON.stringify(
          {
            format,
            active: tabs.indexOf(current),
            tabs: tabs.map(({ branch, text }) => ({ branch, text })),
          },
          null,
          2,
        ),
      ],
      { type: "application/json" },
    );
    if (body.size > maxBytes)
      return report(
        "Tab file exceeds 1 MiB. Use Download SQL for individual drafts.",
      );
    const a = document.createElement("a");
    a.href = URL.createObjectURL(body);
    a.download = "pgarbor-tabs.json";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 30000);
  }
  async function openFile(file: File) {
    report("");
    read(true);
    stage(undefined);
    try {
      if (!file.size || file.size > maxBytes) throw Error();
      const data = JSON.parse(await file.text());
      if (
        data?.format !== format ||
        !Array.isArray(data.tabs) ||
        !data.tabs.length ||
        data.tabs.length > maxTabs ||
        !Number.isInteger(data.active) ||
        data.active < 0 ||
        data.active >= data.tabs.length
      )
        throw Error();
      const drafts: Draft[] = data.tabs.map((item: unknown) => {
        if (
          !item ||
          typeof item !== "object" ||
          !("branch" in item) ||
          typeof item.branch !== "string" ||
          !("text" in item) ||
          typeof item.text !== "string"
        )
          throw Error();
        return { branch: item.branch, text: item.text };
      });
      if (drafts.some((d) => !branches.includes(d.branch)))
        return report(
          "A branch in this file is missing. Open the matching project and try again.",
        );
      stage({ drafts, active: data.active });
    } catch {
      report("Choose a valid PGArbor tab file up to 1 MiB.");
    } finally {
      read(false);
    }
  }
  return (
    <div className="grid min-w-0 grid-cols-1 gap-2 border-b bg-slate-50/60 px-3 py-2">
      <div
        className="flex min-w-0 flex-wrap gap-1"
        role="group"
        aria-label="Query tabs"
      >
        {tabs.map((tab, i) => (
          <Button
            key={tab.id}
            variant={tab === current ? "default" : "outline"}
            size="sm"
            className="max-w-full"
            aria-pressed={tab === current}
            disabled={busy || loading}
            onClick={() => activate(tab.id)}
          >
            <span className="truncate">
              Query {i + 1} · {tab.branch}
            </span>
          </Button>
        ))}
      </div>
      <div className="flex flex-wrap gap-1">
        <Button
          size="sm"
          variant="ghost"
          disabled={busy || loading || full}
          onClick={() => add()}
        >
          <Plus />
          New tab
        </Button>
        <Button
          size="sm"
          variant="ghost"
          disabled={busy || loading || full}
          onClick={() => add(current.text)}
        >
          <Copy />
          Duplicate tab
        </Button>
        <Button
          size="sm"
          variant="ghost"
          disabled={busy || loading}
          onClick={close}
        >
          <X />
          Close tab
        </Button>
      </div>
      {full && <small>Eight tabs open. Close a tab to add another.</small>}
      <details className="min-w-0 text-xs">
        <summary className="cursor-pointer font-medium">Tab files</summary>
        <p className="my-2">
          Tabs disappear when you leave. Download all SQL and branch names in
          one plain JSON file. Results stay out of the file. Keep it private.
        </p>
        <Button
          variant="outline"
          size="sm"
          disabled={busy || loading}
          onClick={download}
        >
          <Download />
          Download tabs
        </Button>
        <label className="mt-3 block">
          Open tab file
          <Input
            type="file"
            accept=".json"
            disabled={busy || loading}
            onChange={(e) => {
              const file = e.target.files?.[0];
              e.target.value = "";
              if (file) void openFile(file);
            }}
          />
        </label>
        {pending && (
          <div className="mt-2 grid min-w-0 gap-2 rounded-md border bg-white p-3">
            <strong className="break-all">
              Replace all tabs and results in {name}?
            </strong>
            <p>
              Review each draft and destination branch. Loading tabs does not
              run SQL.
            </p>
            {pending.drafts.map((d, i) => (
              <details key={i} className="min-w-0">
                <summary className="cursor-pointer break-all">
                  Query {i + 1} · {d.branch}
                  {i === pending.active ? " (active)" : ""}
                </summary>
                <pre className="max-h-36 overflow-auto whitespace-pre-wrap break-all">
                  {d.text}
                </pre>
              </details>
            ))}
            <div className="flex flex-wrap gap-2">
              <Button
                size="sm"
                disabled={busy}
                onClick={() => {
                  restore(pending.drafts, pending.active);
                  stage(undefined);
                  report(
                    "Tabs loaded. Review SQL and branch names before running.",
                  );
                }}
              >
                Replace tabs
              </Button>
              <Button
                size="sm"
                variant="outline"
                onClick={() => stage(undefined)}
              >
                Cancel import
              </Button>
            </div>
          </div>
        )}
        {message && (
          <p className="mt-2" role="status">
            {message}
          </p>
        )}
      </details>
    </div>
  );
}
