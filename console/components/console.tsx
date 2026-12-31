"use client";
import { starters, type Starter } from "@/lib/starters";
import { startWorker } from "@/lib/browser-engine";
import type { Cloud } from "./free-workspace";
import type { ReviewOrigin } from "./review-origin";
import {
  useState,
  useRef,
  useEffect,
  useMemo,
  useSyncExternalStore,
} from "react";
import { festival } from "../public/runtime/festival.js";
import dynamic from "next/dynamic";
import Image from "next/image";
import Link from "next/link";
import {
  GitBranch,
  TerminalSquare,
  Table2,
  BookOpen,
  Users,
  Activity,
  ArrowUpRight,
  Plus,
  Play,
  Copy,
  ArrowRightLeft,
  Database,
  Check,
  ChevronsUpDown,
  Clock3,
  Download,
  CloudUpload,
  RotateCcw,
  ChevronRight,
  ChevronDown,
} from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import ResultView, { type Result } from "./result-view";
import {
  Dialog,
  DialogHeader,
  DialogContent,
  DialogTitle,
  DialogDescription,
} from "@/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuTrigger,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
} from "@/components/ui/dropdown-menu";
import { Toaster, toast } from "sonner";
import { ShareSql } from "./share-sql";
import Migration, { type Preview } from "./migration";
import Snapshots, { type Branch } from "./snapshots";
import Files, { type Opened } from "./files";
import PlaygroundCopy from "./playground-copy";
const Editor = dynamic(() => import("./editor"), {
  ssr: false,
  loading: () => <div className="h-[205px] p-4">Loading editor…</div>,
});
const Plans = dynamic(() => import("./plans"));
const Teams = dynamic(() => import("./teams"), { ssr: false });
const starter = `SELECT a.name AS artist, a.genre, s.price,
       SUM(t.tickets) AS tickets,
       SUM(t.tickets * s.price) AS revenue
FROM artists a JOIN shows s ON a.id = s.artist_id
JOIN sales t ON s.id = t.show_id
GROUP BY a.name, a.genre, s.price
ORDER BY revenue DESC;`;
const nav = [
  ["SQL editor", TerminalSquare],
  ["Branches", GitBranch],
  ["Activity", Activity],
  ["Teams", Users],
] as const;
type Page = (typeof nav)[number][0];
type Response = {
  directory?: Branch[];
  image?: ArrayBuffer;
  active: string;
  ms: string;
  error?: string;
  txn: string;
  results: Result[];
  schema?: string[][];
  fatal?: boolean;
};
type Job = {
  snapshot?: string;
  restore?: { branch: string; label: string };
  image?: ArrayBuffer;
  upload?: boolean;
  cloudCopy?: boolean;
  save?: boolean;
  preview?: boolean;
  sql?: string;
  start?: boolean;
  template?: Starter;
  branch?: string;
  fork?: string;
  table?: string;
  compare?: string;
};
const quote = (s: string) => '"' + s.replaceAll('"', '""') + '"';
const showTable = (name: string) =>
  "SELECT * FROM public." + quote(name) + " LIMIT 100;";
const subscribeNavigation = (change: () => void) => {
  window.addEventListener("popstate", change);
  return () => window.removeEventListener("popstate", change);
};
export default function Console({
  cloud,
  demo = false,
  identity,
  pilot,
}: {
  cloud?: Cloud;
  demo?: boolean;
  identity: "github" | "workforce" | "vercel" | null;
  pilot: boolean;
}) {
  const [epoch, reset] = useState(0);
  return (
    <Workspace
      key={epoch}
      cloud={cloud}
      demo={demo}
      identity={identity}
      pilot={pilot}
      reset={() => reset(epoch + 1)}
    />
  );
}
function Workspace({
  cloud,
  demo,
  identity,
  pilot,
  reset,
}: {
  cloud?: Cloud;
  demo?: boolean;
  identity: "github" | "workforce" | "vercel" | null;
  pilot: boolean;
  reset: () => void;
}) {
  const worker = useRef<Worker | null>(null);
  const entry = useSyncExternalStore(
    subscribeNavigation,
    () => new URLSearchParams(location.search).get("teams"),
    () => null,
  );
  const [selected, go] = useState<Page | null>(null);
  const page =
    selected ??
    (identity && (entry === "open" || entry === "retry")
      ? "Teams"
      : "SQL editor");
  const [copy, prepareCopy] = useState<ArrayBuffer>();
  const [preview, stage] = useState<ArrayBuffer | null>(null);
  const [template, setTemplate] = useState<Starter | undefined>(
    cloud?.template,
  );
  const [filename, setFilename] = useState("");
  const [revision, setRevision] = useState(0);
  const [active, activate] = useState("main");
  const [branches, setBranches] = useState<Branch[]>([
    { name: "main", from: "", snapshots: [] },
  ]);
  const [schema, setSchema] = useState<string[][]>([]);
  const [text, edit] = useState(
    cloud?.template?.query ??
      (cloud
        ? "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' ORDER BY table_name;"
        : starter),
  );
  const [saving, setSaving] = useState(false);
  const [dirty, setDirty] = useState(false);
  useEffect(() => {
    if (!cloud || !dirty) return;
    const warn = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = true;
    };
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [cloud, dirty]);
  const [results, show] = useState<Result[]>([]);
  const [history, log] = useState<
    { job: Job; branch: string; ms: string; error?: string }[]
  >([]);
  const [dialog, open] = useState("");
  const [busy, setBusy] = useState(true);
  const [fatal, fail] = useState(false);
  const [err, setError] = useState("");
  const [txn, transaction] = useState("I");
  const [index, select] = useState(0);
  const [expanded, expand] = useState("");
  const catalog = useMemo(() => {
    const map: Record<string, string[]> = Object.create(null);
    for (const [table, col] of schema) (map[table] ??= []).push(col);
    return map;
  }, [schema]);
  const tables = Object.keys(catalog);
  const job = useRef<Job>({ start: true, sql: starter });
  const inFlight = useRef(true);
  useEffect(() => {
    const w = new Worker("/runtime/engine.js", { type: "module" });
    worker.current = w;
    w.onerror = () => {
      fail(true);
      setBusy(false);
      setError("The engine stopped. Reset this session to reconnect.");
    };
    w.onmessage = ({ data: d }: { data: Response }) => {
      const task = job.current;
      inFlight.current = false;
      setBusy(false);
      if (task.image && task.branch && d.active !== task.branch) {
        w.terminate();
        fail(true);
        setError(
          "Could not open the selected branch. Return to Projects and refresh.",
        );
        return;
      }
      if (task.upload && cloud && d.image) {
        setSaving(true);
        cloud
          .save(d.image)
          .then(
            () => {
              setDirty(false);
              toast.success("All branches saved");
            },
            (e) => toast.error(e.message || "Cloud save failed"),
          )
          .finally(() => setSaving(false));
        return;
      }
      if (task.cloudCopy && d.image) {
        prepareCopy(d.image);
        return;
      }
      if (task.save) {
        if (d.image && task.preview) {
          if (d.image.byteLength > 16 * 1024 * 1024)
            toast.error("Preview supports databases up to 16 MiB.");
          else stage(d.image);
          return;
        }
        if (d.image) {
          const a = document.createElement("a");
          a.href = URL.createObjectURL(
            new Blob([d.image], { type: "application/octet-stream" }),
          );
          a.download = "pgarbor-copy.pga";
          a.click();
          setTimeout(() => URL.revokeObjectURL(a.href), 5000);
          if (d.image.byteLength > 16 * 1024 * 1024)
            toast.warning(
              "This file exceeds the browser limit. Open it with the CLI.",
            );
        } else {
          if (d.fatal) fail(true);
          toast.error(d.error || "Save failed");
        }
        return;
      }
      if (task.start && task.fork && task.sql) {
        setTemplate(task.template);
        const example = task.sql;
        edit((current) => (current === starter ? example : current));
      }
      activate(d.active);
      setError(d.error || "");
      if (d.fatal) fail(true);
      if (d.schema) setSchema(d.schema);
      if (d.txn) transaction(d.txn);
      if (d.directory) setBranches(d.directory);
      if (task.fork && !d.error && !task.start)
        toast.success("Switched to " + d.active);
      log((h) =>
        [{ job: task, branch: d.active, ms: d.ms, error: d.error }, ...h].slice(
          0,
          50,
        ),
      );
      if (task.snapshot) {
        if (d.error) toast.error(d.error);
        else toast.success("Saved " + task.snapshot + " on " + d.active);
        return;
      }
      show(d.results || []);
      select(Math.max(0, (d.results?.length || 1) - 1));
    };
    if (
      !identity &&
      (location.pathname.replace(/\/$/, "") === "/demo" ||
        new URLSearchParams(location.search).get("playground") === "festival")
    ) {
      const slug = new URLSearchParams(location.search).get("template");
      const template = demo
        ? starters.find((item) => item.id === slug)
        : undefined;
      job.current = {
        template,
        start: true,
        fork: "preview",
        sql: template?.query ?? festival["Sales by stage"],
      };
    }
    if (cloud) job.current = { image: cloud.image, branch: cloud.branch };
    // Skip React's discarded development mount before starting the WASM fetch.
    queueMicrotask(() => {
      if (worker.current === w) startWorker(w, job.current);
    });
    return () => {
      worker.current?.terminate();
      worker.current = null;
    };
  }, [identity, cloud, demo]);
  const [origin, setOrigin] = useState<ReviewOrigin>();
  function replace(
    candidate: Worker,
    name: string,
    data: Opened,
    branch?: string,
    source?: ReviewOrigin,
  ) {
    const previous = worker.current;
    if (!previous || inFlight.current) {
      candidate.terminate();
      return;
    }
    candidate.onmessage = previous.onmessage;
    candidate.onerror = previous.onerror;
    worker.current = candidate;
    previous.terminate();
    setOrigin(source);
    const migration = source?.migration;
    setTemplate(undefined);
    setFilename(name);
    setRevision((value) => value + 1);
    setBranches(data.directory);
    setSchema(data.schema);
    activate(branch || "main");
    show([]);
    expand("");
    select(0);
    log([]);
    setError("");
    edit(
      migration ??
        "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' ORDER BY table_name;",
    );
    go("SQL editor");
    if (migration)
      toast.info("Attached SQL loaded. Inspect it before running.");
    toast.success(branch ? "Opened " + branch : "Opened a local copy");
  }
  function keep(candidate: Worker, data: Preview, sql: string) {
    const previous = worker.current;
    if (!previous || inFlight.current) {
      candidate.terminate();
      stage(null);
      return;
    }
    candidate.onmessage = previous.onmessage;
    candidate.onerror = previous.onerror;
    worker.current = candidate;
    previous.terminate();
    setBranches(data.directory);
    activate(data.active);
    setSchema(data.schema);
    edit(sql);
    show(data.results);
    log((h) =>
      [{ job: { sql }, branch: data.active, ms: data.ms }, ...h].slice(0, 50),
    );
    select(Math.max(0, data.results.length - 1));
    setError("");
    expand("");
    stage(null);
    if (cloud) setDirty(true);
    toast.success("Switched to " + data.active);
  }
  function run(task: Job) {
    if (saving || inFlight.current || fatal || !worker.current) return;
    if (cloud && (task.sql || task.snapshot || task.fork)) setDirty(true);
    job.current = task;
    inFlight.current = true;
    setBusy(true);
    if (!task.save && !task.snapshot) show([]);
    open("");
    if (!task.snapshot) go("SQL editor");
    worker.current.postMessage(task);
  }
  function query(sql: string) {
    edit(sql);
    run({ sql });
  }
  const locked = saving || busy || fatal;
  const branchLocked = locked || txn !== "I";
  const result = results[index];
  return (
    <div className="shell">
      {demo && copy && (
        <PlaygroundCopy
          image={copy}
          name={filename ? "Playground" : (template?.name ?? "Canopy Festival")}
          branches={branches}
          close={() => prepareCopy(undefined)}
        />
      )}
      <div className="fixed">
        <Toaster position="bottom-right" />
      </div>
      <header className="topbar">
        <Link className="brand" href="/" aria-label="PGArbor home">
          <Image src="/icon.svg" width={27} height={27} alt="" />
          <span>PGArbor</span>
        </Link>
        <div className="crumb">
          <ChevronRight />
          <span className="truncate">
            {cloud?.name || filename || template?.name || "Canopy Festival"}
          </span>
          <ChevronRight />
        </div>
        <DropdownMenu>
          <DropdownMenuTrigger
            render={
              <Button
                className="branch-switch"
                aria-label={"Switch branch, current branch " + active}
                title={active}
                variant="outline"
                disabled={branchLocked}
              />
            }
          >
            <GitBranch />
            <span className="truncate">{active}</span>
            <ChevronsUpDown />
          </DropdownMenuTrigger>
          <DropdownMenuContent align="start" className="w-64 max-w-[90vw]">
            <div className="px-2 py-1.5 text-xs text-muted-foreground truncate">
              {cloud?.name || filename || template?.name || "Canopy Festival"} ·{" "}
              {branches.length} {branches.length === 1 ? "branch" : "branches"}
            </div>
            <DropdownMenuSeparator />
            {branches.map((b) => (
              <DropdownMenuItem
                key={b.name}
                onClick={() => {
                  if (b.name !== active) run({ branch: b.name });
                }}
              >
                <GitBranch />
                <span className="grid min-w-0 flex-1">
                  <span className="break-all font-mono text-xs">{b.name}</span>
                  <small className="truncate">
                    {b.from ? "From " + b.from : "Original branch"} ·{" "}
                    {b.snapshots.length}{" "}
                    {b.snapshots.length === 1 ? "snapshot" : "snapshots"}
                  </small>
                </span>
                {b.name === active && <Check />}
              </DropdownMenuItem>
            ))}
            <DropdownMenuSeparator />
            <DropdownMenuItem onClick={() => open("branch")}>
              <Plus />
              New branch
            </DropdownMenuItem>
            <DropdownMenuItem onClick={() => go("Branches")}>
              <GitBranch />
              Manage branches
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
        <div className="grow" />
        <a href="/docs" target="_blank" rel="noreferrer" aria-label="Docs">
          <BookOpen />
          <span>Docs</span>
          <ArrowUpRight />
        </a>
        {cloud ? (
          <Button variant="outline" onClick={cloud.leave} disabled={saving}>
            Projects
          </Button>
        ) : (
          <Button
            variant="ghost"
            aria-label="Reset"
            onClick={() => open("reset")}
          >
            <RotateCcw />
            <span>Reset</span>
          </Button>
        )}
      </header>
      <aside>
        <div className="label">Workspace</div>
        <div className="project">
          <div className="mark">
            <Database />
          </div>
          <div>
            <span className="block max-w-36 truncate">
              {cloud?.name || filename || template?.name || "Canopy Festival"}
            </span>
            <small>
              {cloud
                ? "Private · Free"
                : filename
                  ? "Local copy"
                  : "Sample database"}
            </small>
          </div>
        </div>
        <nav>
          {nav
            .filter(([name]) => !cloud || name !== "Teams")
            .map(([name, Icon]) => (
              <button
                key={name}
                aria-current={name === page ? "page" : undefined}
                onClick={() => go(name)}
              >
                <Icon />
                {name}
                {name === "Branches" && (
                  <span className="count">{branches.length}</span>
                )}
              </button>
            ))}
        </nav>
        <div className="tree">
          <div className="label">
            Public schema <span>{tables.length}</span>
          </div>
          {tables.map((t) => (
            <div key={t}>
              <div className="tree-row">
                <button
                  aria-label={"Columns of " + t}
                  aria-expanded={expanded === t}
                  onClick={() => expand(expanded === t ? "" : t)}
                >
                  {expanded === t ? <ChevronDown /> : <ChevronRight />}
                </button>
                <button disabled={locked} onClick={() => query(showTable(t))}>
                  <Table2 />
                  {t}
                </button>
              </div>
              {expanded === t &&
                schema
                  .filter(([name]) => name === t)
                  .map(([, col, type]) => (
                    <div className="col" key={col}>
                      {col}
                      <small>{type}</small>
                    </div>
                  ))}
            </div>
          ))}
        </div>
        <div className="foot">
          <span className={fatal ? "offline" : "dot"} />
          {fatal ? "Offline" : busy ? "Working…" : "Engine ready"}
          <small>PGArbor · WebAssembly</small>
        </div>
      </aside>
      <main>
        <div className="canvas">
          <div className="toolbar">
            <div className="workspace-title">
              <h1 className="truncate">
                {cloud && page === "SQL editor"
                  ? cloud.name
                  : filename && page === "SQL editor"
                    ? filename
                    : page}
              </h1>
              <small>
                {cloud ? (
                  saving ? (
                    "Saving…"
                  ) : dirty ? (
                    "Changes in this tab · Save all branches before leaving"
                  ) : (
                    "Private cloud copy · SQL runs in this tab"
                  )
                ) : (
                  <>
                    {filename ? "Local copy" : "In this tab"} · Save a .pga file
                    before leaving
                  </>
                )}
              </small>
            </div>
            <div className="grow" />
            {demo && (
              <Button
                disabled={branchLocked}
                aria-label="Save a cloud copy"
                title="Save a cloud copy"
                onClick={() => run({ save: true, cloudCopy: true })}
              >
                <CloudUpload />
                <span className="hidden sm:inline">Save online</span>
              </Button>
            )}
            {cloud ? (
              <>
                <Button
                  variant="outline"
                  size="icon"
                  aria-label="Download .pga"
                  disabled={branchLocked}
                  onClick={() => run({ save: true })}
                >
                  <Download />
                </Button>
                <Button
                  disabled={branchLocked}
                  onClick={() => run({ save: true, upload: true })}
                >
                  Save to cloud
                </Button>
              </>
            ) : (
              <Files
                pilot={!!identity && pilot && !preview}
                disabled={branchLocked}
                save={() => run({ save: true })}
                replace={replace}
              />
            )}
            <Button
              disabled={branchLocked}
              variant="outline"
              onClick={() => open("branch")}
            >
              <Plus />
              New branch
            </Button>
          </div>
          {page === "SQL editor" && (
            <>
              <div className="panel">
                <div className="strip">
                  <span>
                    <TerminalSquare />
                    Query
                  </span>
                  <div className="grow" />
                  <DropdownMenu>
                    <DropdownMenuTrigger
                      render={<Button variant="ghost" size="sm" />}
                    >
                      Examples
                      <ChevronDown />
                    </DropdownMenuTrigger>
                    <DropdownMenuContent>
                      {template ? (
                        <>
                          <DropdownMenuItem
                            onClick={() => edit(template.query)}
                          >
                            Baseline query
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            onClick={() =>
                              edit(template.change + "\n\n" + template.query)
                            }
                          >
                            {template.action}
                          </DropdownMenuItem>
                        </>
                      ) : filename || cloud ? (
                        <DropdownMenuItem
                          onClick={() =>
                            edit("SELECT current_database(), version();")
                          }
                        >
                          Database version
                        </DropdownMenuItem>
                      ) : (
                        <>
                          <DropdownMenuItem onClick={() => edit(starter)}>
                            Revenue by artist
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            onClick={() =>
                              edit(
                                "SELECT genre, COUNT(*) AS artists FROM artists GROUP BY genre;",
                              )
                            }
                          >
                            Artists by genre
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            onClick={() =>
                              edit(
                                "UPDATE shows SET price = price + 5 WHERE id = 1 RETURNING *;",
                              )
                            }
                          >
                            Raise one ticket price
                          </DropdownMenuItem>
                          {Object.entries(festival).map(([name, sql]) => (
                            <DropdownMenuItem
                              key={name}
                              onClick={() => edit(sql)}
                            >
                              {name}
                            </DropdownMenuItem>
                          ))}
                        </>
                      )}
                      {tables.map((t) => (
                        <DropdownMenuItem
                          key={t}
                          onClick={() => edit(showTable(t))}
                        >
                          Browse {t}
                        </DropdownMenuItem>
                      ))}
                    </DropdownMenuContent>
                  </DropdownMenu>
                  <Button
                    size="icon-sm"
                    variant="ghost"
                    aria-label="Copy SQL"
                    onClick={async () => {
                      try {
                        await navigator.clipboard.writeText(text);
                        toast.success("SQL copied");
                      } catch {
                        toast.error("Clipboard unavailable");
                      }
                    }}
                  >
                    <Copy />
                  </Button>
                  {demo && !identity && !filename && (
                    <ShareSql
                      template={template}
                      text={text}
                      locked={locked}
                      load={(sql) => {
                        edit(sql);
                        show([]);
                        select(0);
                        setError("");
                      }}
                    />
                  )}
                </div>
                <Editor
                  key={revision}
                  value={text}
                  onRun={(sql) => run({ sql })}
                  onChange={edit}
                  schema={catalog}
                />
                <div className="strip bottom">
                  {txn !== "I" ? (
                    <Button
                      variant="outline"
                      disabled={locked}
                      onClick={() => run({ sql: "ROLLBACK;" })}
                    >
                      Roll back transaction
                    </Button>
                  ) : (
                    <span className="muted">
                      {tables.length} tables · public
                    </span>
                  )}
                  <div className="grow" />
                  <Button
                    disabled={branchLocked}
                    variant="outline"
                    onClick={() => run({ save: true, preview: true })}
                  >
                    Preview SQL
                  </Button>
                  {branches.length > 1 && (
                    <Button
                      variant="ghost"
                      disabled={branchLocked || !tables.length}
                      onClick={() => open("compare")}
                    >
                      <ArrowRightLeft />
                      Compare
                    </Button>
                  )}
                  <Button
                    disabled={locked || !text.trim()}
                    onClick={() => run({ sql: text })}
                  >
                    <Play fill="currentColor" />
                    Run SQL <kbd>⌘ ↵</kbd>
                  </Button>
                </div>
              </div>
              <div className="panel results" aria-live="polite">
                <div className="strip">
                  <span>
                    <Table2 />
                    Results
                  </span>
                  {results.length > 1 && (
                    <select
                      aria-label="Statement"
                      value={index}
                      onChange={(e) => select(+e.target.value)}
                    >
                      {results.map((_, i) => (
                        <option key={i} value={i}>
                          Statement {i + 1}
                        </option>
                      ))}
                    </select>
                  )}
                  <div className="grow" />
                  {result && !busy && (
                    <>
                      <span className="muted">
                        {result.total > result.rows.length
                          ? result.rows.length + " of "
                          : ""}
                        {result.total} rows
                      </span>
                      <span className="muted">
                        <Clock3 />
                        {history.find((entry) => !entry.job.snapshot)?.ms} ms
                      </span>
                    </>
                  )}
                </div>
                {busy ? (
                  <div className="empty">Running in this tab…</div>
                ) : err ? (
                  <div role="alert" className="empty text-red-700">
                    {err}
                  </div>
                ) : result?.columns?.length ? (
                  <ResultView key={index} result={result} />
                ) : (
                  <div className="empty">
                    {result?.tag || "Run SQL to see results on " + active + "."}
                  </div>
                )}
              </div>
            </>
          )}
          {page === "Branches" && (
            <>
              <div className="panel">
                {branches.map((b) => (
                  <div className="record" key={b.name}>
                    <GitBranch />
                    <div className="min-w-0 break-all">
                      {b.name}
                      <small>
                        {b.from
                          ? "From " + b.from
                          : filename
                            ? "From file"
                            : "Original branch"}
                      </small>
                    </div>
                    <div className="grow" />
                    {b.name === active ? (
                      <Badge>Current</Badge>
                    ) : (
                      <Button
                        disabled={branchLocked}
                        variant="outline"
                        onClick={() => run({ branch: b.name })}
                      >
                        Switch
                      </Button>
                    )}
                  </div>
                ))}
              </div>
              <Snapshots
                branches={branches}
                active={active}
                disabled={branchLocked}
                inTransaction={txn !== "I"}
                save={(snapshot) => run({ snapshot })}
                restore={(restore, fork) => run({ restore, fork })}
              />
            </>
          )}
          {page === "Activity" && (
            <div className="panel">
              {history.map(({ job, branch, ms, error }, i) => (
                <div className="record" key={i}>
                  <Activity />
                  <div className="min-w-0">
                    <small>
                      {branch} · {error ? "Failed" : ms + " ms"}
                    </small>
                    <code className="truncate block">
                      {job.sql ||
                        (job.snapshot
                          ? "Saved snapshot " + job.snapshot
                          : job.restore
                            ? "Recovered " +
                              job.restore.branch +
                              " / " +
                              job.restore.label
                            : job.compare
                              ? "Compared " + job.table
                              : job.fork
                                ? "Created branch"
                                : "Switched branch")}
                    </code>
                  </div>
                  <div className="grow" />
                  {job.sql && (
                    <Button
                      variant="outline"
                      onClick={() => {
                        edit(job.sql!);
                        go("SQL editor");
                      }}
                    >
                      Open SQL
                    </Button>
                  )}
                </div>
              ))}
            </div>
          )}
          {page === "Teams" &&
            (identity ? (
              <Teams
                pilot={pilot}
                provider={identity}
                retry={entry === "retry"}
              />
            ) : (
              <Plans />
            ))}
        </div>
      </main>
      {preview && (
        <Migration
          origin={origin}
          image={preview}
          base={active}
          initial={text}
          catalog={catalog}
          branches={branches.map((b) => b.name)}
          cancel={() => stage(null)}
          keep={keep}
        />
      )}
      <Dialog
        open={!!dialog}
        onOpenChange={(v) => {
          if (!v) open("");
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>
              {dialog === "branch"
                ? "New branch"
                : dialog === "compare"
                  ? "Compare rows"
                  : "Reset this workspace?"}
            </DialogTitle>
            <DialogDescription>
              {dialog === "branch"
                ? "Fork committed data from " +
                  active +
                  " and switch to the new branch."
                : dialog === "compare"
                  ? "Compare a table on " + active + " with another branch."
                  : "All changes, branches and query history in this tab will be lost."}
            </DialogDescription>
          </DialogHeader>
          {dialog === "branch" ? (
            <form
              className="space-y-4"
              onSubmit={(e) => {
                e.preventDefault();
                const name = String(new FormData(e.currentTarget).get("name"));
                if (branches.some((b) => b.name === name))
                  return toast.error("Name already in use");
                run({ fork: name, branch: active });
              }}
            >
              <Input
                name="name"
                aria-label="Branch name"
                placeholder="ticket-pricing"
                required
                maxLength={32}
                pattern="[a-z][a-z0-9_\-]{0,31}"
                title="Start with a lowercase letter. Use lowercase letters, digits, underscores and dashes."
              />
              <Button type="submit">Create branch</Button>
            </form>
          ) : dialog === "compare" ? (
            <form
              className="space-y-3"
              onSubmit={(e) => {
                e.preventDefault();
                const f = new FormData(e.currentTarget);
                run({
                  compare: String(f.get("branch")),
                  table: String(f.get("table")),
                });
              }}
            >
              <label>
                Compare with
                <select name="branch">
                  {branches
                    .filter((b) => b.name !== active)
                    .map((b) => (
                      <option key={b.name} value={b.name}>
                        {b.name}
                      </option>
                    ))}
                </select>
              </label>
              <label>
                Table
                <select name="table">
                  {tables.map((t) => (
                    <option key={t} value={t}>
                      {t}
                    </option>
                  ))}
                </select>
              </label>
              <Button type="submit">Compare rows</Button>
            </form>
          ) : (
            <Button variant="destructive" onClick={reset}>
              Reset sandbox
            </Button>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
