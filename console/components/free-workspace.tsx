// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { starters, type Starter } from "@/lib/starters";
import { startWorker } from "@/lib/browser-engine";
import { useState, useEffect, useRef } from "react";
import { createAuthClient } from "better-auth/react";
import { passkeyClient } from "@better-auth/passkey/client";
import Image from "next/image";
import Link from "next/link";
import {
  BookOpen,
  LogOut,
  ArrowUpRight,
  LayoutDashboard,
  Fingerprint,
  ArrowRight,
  History,
  Download,
  Undo2,
} from "lucide-react";
import dynamic from "next/dynamic";
import { ProjectImport } from "./project-import";
import ProjectOverview from "./project-overview";
import { RequestEmail } from "./email-login";
import { WorkplaceLogin } from "./workplace-login";
import { githubLogin } from "./github-login";
import { RecoverPassword } from "./account-recovery";
import { AccountRemoval } from "./account-removal";
import { AccountRecords } from "./account-records";
import { AccountSecurity } from "./account-security";
import { reviewTarget, ReviewLanding } from "./review-link";
import { CloudTeams, type SharedProject } from "./cloud-teams";
import { CloudPreviews, type Preview } from "./cloud-previews";
import CloudSql, { execute } from "./cloud-sql";
import Console from "./console";
import { GithubAccess } from "./github-access";
import TokenAccess from "./token-access";
import CloudBackup, { type Check } from "./cloud-backup";
import { digest } from "./review-origin";
import CloudUsage from "./cloud-usage";
import { AccessReview } from "./access-review";
import { CloudIntegrations } from "./cloud-integrations";
import CloudActivity from "./cloud-activity";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
type Project = {
  paused?: number;
  name: string;
  revision: number;
  updated: string;
  bytes: number;
  editors?: number;
  protectedSave?: number;
};
type Account = {
  pendingReviews?: number;
  workplace?: { slug: string; name: string };
  username: string;
  owner: string;
  project: Project | null;
  history: Omit<Project, "name">[];
};
export type Cloud = {
  template?: Starter;
  branch?: string;
  name: string;
  image: ArrayBuffer;
  save: (data: ArrayBuffer) => Promise<void>;
  leave: () => void;
};
const HistoryReview = dynamic(() => import("./history-review"));
const api = "/api/free";
function keys() {
  return createAuthClient({
    baseURL: location.origin + api,
    plugins: [passkeyClient()],
  });
}
async function me(): Promise<Account | null> {
  const res = await fetch(api + "/me", {
    cache: "no-store",
    signal: AbortSignal.timeout(20000),
  });
  if (res.status === 401) return null;
  if (!res.ok) throw Error("Could not load your account. Try again.");
  return res.json();
}
async function project(
  user: Account,
  method: string,
  name = "",
  image?: ArrayBuffer,
  recovery: boolean | "backup" = false,
) {
  const result = await fetch(api + "/workspace", {
    method,
    headers: {
      "x-workspace-owner": user.owner,
      "x-revision": String(user.project?.revision ?? 0),
      "x-project-name": name,
    },
    body: image,
    cache: "no-store",
  });
  if (result.status === 409 && method === "PUT" && !user.project)
    throw Error(
      "Project or session changed. Refresh Projects before creating a database.",
    );
  if (
    result.status === 409 ||
    (method === "GET" &&
      Number(result.headers.get("x-revision")) !== user.project?.revision)
  )
    throw Error(
      recovery === "backup"
        ? "Project or session changed. Refresh Projects and compare the backup again."
        : recovery
          ? "Project or session changed. Reopen the preview from Projects and check the destination again."
          : "The cloud copy changed. Download your edits using Download .pga before reopening.",
    );
  if (result.status === 413)
    throw Error(
      "Free projects are limited to 1 MiB. Save a local copy using Download .pga.",
    );
  if (!result.ok)
    throw Error("Could not access your project. Check your session and retry.");
  return result;
}
// OAuth redirects return to /console. Carry only a public starter ID in this tab.
const pendingStarter = "pgarbor:new-project-starter";
function requestedStarter() {
  const slug = new URLSearchParams(location.search).get("template");
  let id = slug;
  try {
    const [saved, expires] = (
      sessionStorage.getItem(pendingStarter) ?? ""
    ).split(":");
    sessionStorage.removeItem(pendingStarter);
    if (!slug && Number(expires) > Date.now()) id = saved;
  } catch {
    /* Some browsers disable session storage. */
  }
  return starters.find((item) => item.id === id);
}

async function createImage(
  blank: boolean,
  template?: Starter,
): Promise<ArrayBuffer> {
  const worker = new Worker("/runtime/engine.js", { type: "module" });
  try {
    return await new Promise((resolve, reject) => {
      const timer = setTimeout(
        () => reject(Error("Database startup timed out.")),
        30000,
      );
      worker.onerror = () => {
        clearTimeout(timer);
        reject(Error("Database startup failed."));
      };
      worker.onmessage = ({ data }) => {
        if (data.error) {
          clearTimeout(timer);
          reject(Error("Database startup failed."));
        } else if (data.image) {
          clearTimeout(timer);
          resolve(data.image);
        } else worker.postMessage({ save: true });
      };
      startWorker(worker, {
        start: true,
        blank,
        template,
        fork: template ? "preview" : undefined,
      });
    });
  } finally {
    worker.terminate();
  }
}
export default function FreeWorkspace() {
  const previewDialog = useRef<{ openFrom: (revision: number) => void }>(null);
  const [preview, setPreview] = useState<Preview>();
  const [reviewId, targetReview] = useState("");
  const [shared, setShared] = useState<SharedProject>();
  const [requested, requestStarter] = useState<Starter>();
  const [cloudSql, setSql] = useState<
    Awaited<ReturnType<typeof execute>> & {
      initialBranch?: string;
      template?: Starter;
    }
  >();
  const [user, setUser] = useState<Account | null>(null);
  const [busy, setBusy] = useState(true);
  const [error, fail] = useState("");
  const [verified, setVerified] = useState<{
    owner: string;
    revision: number;
    imported: boolean;
  }>();
  const [comparison, compare] = useState<{
    owner: string;
    head: number;
    source: number;
    current: ArrayBuffer;
    previous: ArrayBuffer;
  }>();
  const [restored, setRestored] = useState<number>();
  const [email, enableEmail] = useState(false);
  const [sso, enableSso] = useState(false);
  const [github, enableGithub] = useState(false);
  const [resetMode, setResetMode] = useState<"off" | "reset" | "done">("off");
  const [signUp, register] = useState(true);
  const [checkSession, offerCheck] = useState(false);
  const [cooldown, waitUntil] = useState({ signup: 0, signin: 0 });
  const [now, tick] = useState(0);
  const deadline = signUp ? cooldown.signup : cooldown.signin;
  const seconds = Math.max(0, Math.ceil((deadline - now) / 1000));
  useEffect(() => {
    if (!deadline) return;
    const timer = window.setInterval(() => {
      const current = Date.now();
      tick(current);
      if (current >= deadline) window.clearInterval(timer);
    }, 500);
    return () => window.clearInterval(timer);
  }, [deadline]);
  const [workspace, open] = useState<Cloud | null>(null);

  useEffect(() => {
    let alive = true;
    fetch(api + "/providers", { cache: "no-store" })
      .then(async (res) => {
        if (res.ok) {
          const data = await res.json();
          if (alive) {
            enableEmail(data.email === true);
            enableGithub(data.github === true);
            enableSso(data.sso === true);
          }
        }
      })
      .catch(() => {});
    function restoreDestination(signedIn: boolean) {
      const target = reviewTarget(signedIn);
      targetReview(target);
      if (target) register(false);
      else requestStarter(requestedStarter());
    }
    me()
      .then((data) => {
        if (alive) {
          restoreDestination(!!data);
          setUser(data);
          if (new URLSearchParams(location.search).get("login") === "sso")
            fail(
              "Organization sign-in did not finish. Check your sign-in code and verified email with your administrator.",
            );
          if (new URLSearchParams(location.search).get("login") === "failed") {
            fail(
              "GitHub sign-in did not finish. If you already have a PGArbor account, sign in and link GitHub in Account security.",
            );
          }
        }
      })
      .catch(() => {
        if (alive) {
          restoreDestination(false);
          offerCheck(true);
          fail(
            "Could not load your account. Check your session before signing up.",
          );
        }
      })
      .finally(() => {
        if (alive) setBusy(false);
      });
    return () => {
      alive = false;
    };
  }, []);
  useEffect(() => {
    if (user) reviewTarget(true);
    function follow() {
      const id = reviewTarget(!!user);
      targetReview(id);
      if (id) register(false);
    }
    window.addEventListener("hashchange", follow);
    return () => window.removeEventListener("hashchange", follow);
  }, [user]);

  async function perform(action: () => Promise<void>) {
    if (busy) return;
    setBusy(true);
    fail("");
    try {
      await action();
    } catch (e) {
      fail(e instanceof Error ? e.message : "Could not complete this action.");
    } finally {
      setBusy(false);
    }
  }
  async function restoreBackup(
    user: Account,
    name: string,
    backup: Check,
    imported = false,
  ) {
    const result = await project(user, "PUT", name, backup.image, "backup");
    const revision = Number(result.headers.get("x-revision"));
    const latest = await me();
    setUser(latest);
    if (
      !latest ||
      latest.owner !== user.owner ||
      latest.project?.revision !== revision
    )
      throw Error(
        "Backup saved but the session or revision changed. Refresh Projects to check it.",
      );
    const bytes = await (await project(latest, "GET")).arrayBuffer();
    if ((await digest(bytes)) !== backup.hash)
      throw Error(
        "The saved bytes differ from your backup. Keep your original file and check Projects.",
      );
    setVerified({ owner: user.owner, revision, imported });
  }
  async function version(
    account: Account,
    source: number,
    action: "download" | "restore" | "compare",
  ) {
    if (!account.project) return;
    const restore = action === "restore";
    if (
      restore &&
      !confirm(
        `Restore every branch from revision ${source}? Active editors will still have access. Your current database will move into history. The oldest previous save may expire.`,
      )
    )
      return;
    const res = await fetch(api + "/workspace/history?revision=" + source, {
      method: restore ? "POST" : "GET",
      cache: "no-store",
      headers: {
        "x-workspace-owner": account.owner,
        "x-revision": String(account.project.revision),
      },
    });
    if (!res.ok)
      throw Error(
        "Could not access that save. Refresh Projects and check the latest history.",
      );
    if (restore) {
      const latest = await me();
      setUser(latest);
      setRestored(
        latest?.owner === account.owner
          ? account.project.revision + 1
          : undefined,
      );
      return;
    }
    if (action === "compare") {
      if (Number(res.headers.get("x-revision")) !== source)
        throw Error("Save changed. Refresh Projects and try again.");
      const current = await project(account, "GET");
      compare({
        owner: account.owner,
        head: account.project.revision,
        source,
        current: await current.arrayBuffer(),
        previous: await res.arrayBuffer(),
      });
      return;
    }
    const link = document.createElement("a");
    link.href = URL.createObjectURL(await res.blob());
    link.download = account.project.name + "-" + source + ".pga";
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 5000);
  }
  async function enter(
    account: Account,
    initial?: ArrayBuffer,
    branch = "main",
    template?: Starter,
  ) {
    if (!account.project)
      throw Error("Project unavailable. Refresh and retry.");
    const image =
      initial ?? (await (await project(account, "GET")).arrayBuffer());
    let current = account;
    const name = account.project.name;
    open({
      template,
      branch,
      image,
      name,
      leave: () => {
        if (
          window.confirm(
            "Return to projects? Unsaved changes in this tab will be lost.",
          )
        )
          location.reload();
      },
      save: async (data) => {
        const res = await project(current, "PUT", name, data);
        current = {
          ...current,
          project: {
            name,
            revision: Number(res.headers.get("x-revision")),
            bytes: data.byteLength,
            updated: "",
          },
        };
      },
    });
  }
  async function openPreview(owner: string, item: Preview) {
    const data = await execute(
      owner,
      item.revision,
      "main",
      "",
      false,
      undefined,
      undefined,
      item.id,
    );
    if (data.error) throw Error(data.error);
    setPreview(item);
    setSql(data);
  }
  async function openCloud(
    account: Account,
    branch: string,
    template?: Starter,
  ) {
    if (!account.project) throw Error("Project unavailable. Refresh Projects.");
    const data = await execute(account.owner, account.project.revision, branch);
    if (data.error) throw Error(data.error);
    if (!data.branches.includes(branch))
      throw Error("Branch unavailable. Reload Projects.");
    setSql({ ...data, initialBranch: branch, template });
  }
  async function openShared(access: SharedProject) {
    if (!user) return;
    const data = await execute(
      user.owner,
      access.revision,
      "main",
      "",
      false,
      undefined,
      access.review ? undefined : access.id,
      undefined,
      access.review?.id,
    );
    if (data.error) throw Error(data.error);
    setShared(access);
    setSql(data);
  }
  if (user && cloudSql && (shared || user.project))
    return (
      <CloudSql
        owner={user.owner}
        name={shared?.name ?? user.project!.name}
        shared={shared}
        preview={preview}
        recovery={
          preview && !shared && user.project
            ? {
                revision: user.project.revision,
                read: async () =>
                  (
                    await project(user, "GET", "", undefined, true)
                  ).arrayBuffer(),
                save: async (image) => {
                  const res = await project(
                    user,
                    "PUT",
                    user.project!.name,
                    image,
                    true,
                  );
                  const revision = Number(res.headers.get("x-revision"));
                  const updated = {
                    ...user,
                    project: {
                      ...user.project!,
                      revision,
                      bytes: image.byteLength,
                    },
                  };
                  setUser(updated);
                  return revision;
                },
              }
            : undefined
        }
        initial={cloudSql}
        initialBranch={cloudSql.initialBranch}
        template={cloudSql.template}
      />
    );
  if (workspace)
    return <Console cloud={workspace} identity={null} pilot={false} />;
  if (user && reviewId)
    return (
      <ReviewLanding
        key={user.owner + reviewId}
        owner={user.owner}
        username={user.username}
        id={reviewId}
        enter={openShared}
        close={() => {
          history.replaceState(history.state, "", "/console");
          targetReview("");
        }}
      />
    );
  const saved = user?.project;
  if (!user)
    return (
      <main className="free-page">
        <section className="free-card">
          <div className="flex items-center justify-between gap-3">
            <strong className="flex items-center gap-2 text-lg">
              <Image src="/icon.svg" width={26} height={26} alt="" /> PGArbor
            </strong>
            <span className="rounded-full bg-emerald-100 px-3 py-1 text-xs font-medium text-emerald-950">
              Free preview
            </span>
          </div>

          <div>
            <h1>
              {resetMode === "reset"
                ? "Reset your password"
                : signUp
                  ? "Create your account"
                  : reviewId
                    ? "Sign in to review"
                    : "Welcome back"}
            </h1>
            <p className="mt-1 text-sm text-muted-foreground">
              {resetMode === "reset"
                ? "For personal accounts. Use your identity provider for workplace sign-in."
                : reviewId
                  ? "Use the account invited to this preview. If you sign in in another tab, reopen the review link there."
                  : "One private database, up to 1 MiB across branches. Run SQL in your browser or in the cloud. Use test data only."}
            </p>
          </div>
          {error && (
            <p role="alert" className="text-sm text-red-700">
              {error}
            </p>
          )}
          {checkSession && resetMode === "off" && (
            <div className="grid gap-2 rounded-lg border bg-muted/40 p-3 text-sm">
              <Button
                variant="outline"
                disabled={busy}
                onClick={() =>
                  perform(async () => {
                    const account = await me().catch(() => {
                      throw Error(
                        "Still unable to reach your account. Check service status and retry.",
                      );
                    });
                    if (!account) {
                      register(false);
                      offerCheck(false);
                      throw Error(
                        "No active session. Enable cookies and sign in with your existing username and password.",
                      );
                    }
                    offerCheck(false);
                    setUser(account);
                  })
                }
              >
                Check my session
              </Button>
              <a
                className="underline text-center"
                href="/status/"
                target="_blank"
                rel="noreferrer"
              >
                Check service status ↗
              </a>
            </div>
          )}
          {requested && resetMode === "off" && (
            <p className="text-sm text-emerald-800">
              Selected starter · {requested.name}. You’ll confirm before
              creating a project.
            </p>
          )}
          {resetMode === "reset" ? (
            <RecoverPassword
              busy={busy}
              perform={perform}
              finish={(done) => {
                fail("");
                setResetMode(done ? "done" : "off");
              }}
            />
          ) : (
            <>
              {resetMode === "done" && (
                <p role="status" className="text-sm">
                  Password reset. Sign in with your new password, then create a
                  new recovery code in Account security.
                </p>
              )}
              {email && <RequestEmail busy={busy} perform={perform} />}
              {sso && <WorkplaceLogin busy={busy} perform={perform} />}

              <form
                className="grid gap-4"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (seconds > 0) return;
                  const data = new FormData(e.currentTarget);
                  void perform(async () => {
                    offerCheck(false);
                    const res = await fetch(
                      api + (signUp ? "/sign-up/email" : "/sign-in/email"),
                      {
                        method: "POST",
                        headers: { "Content-Type": "application/json" },
                        body: JSON.stringify({
                          username: String(data.get("username")).toLowerCase(),
                          password: data.get("password"),
                        }),
                        signal: AbortSignal.timeout(20000),
                      },
                    ).catch(() => null);
                    if (res?.status === 429) {
                      const delay = Number(res.headers.get("retry-after"));
                      const start = Date.now();
                      tick(start);
                      waitUntil((current) => ({
                        ...current,
                        [signUp ? "signup" : "signin"]:
                          start +
                          1000 *
                            (Number.isSafeInteger(delay) &&
                            delay > 0 &&
                            delay <= 60
                              ? delay
                              : 60),
                      }));
                      return;
                    }
                    if (signUp && res && !res.ok) {
                      const issue = await res.json().catch(() => null);
                      if (issue?.code === "pilot_full")
                        throw Error(
                          "The free preview is full. Existing accounts can sign in. You can still use the playground without an account.",
                        );
                      if (issue?.code === "username_unavailable")
                        throw Error(
                          "That username is unavailable. Choose another or sign in if it’s yours.",
                        );
                    }
                    if (!res || res.status >= 500) {
                      offerCheck(true);
                      if (signUp) register(false);
                      throw Error(
                        signUp
                          ? "We couldn’t confirm registration. Check your session before creating another account."
                          : "We couldn’t confirm sign-in. Check your session or try signing in again.",
                      );
                    }
                    if (!res.ok)
                      throw Error(
                        signUp
                          ? "Check your username and use a password of 15–128 characters."
                          : "Check your username and password.",
                      );
                    const account = await me().catch(() => null);
                    if (!account) {
                      offerCheck(true);
                      register(false);
                      throw Error(
                        signUp
                          ? "Account created. Check your session or enable cookies and sign in."
                          : "Sign-in succeeded. Check your session or enable cookies and sign in again.",
                      );
                    }
                    setUser(account);
                  });
                }}
              >
                {github && (
                  <>
                    <Button
                      type="button"
                      variant="outline"
                      disabled={busy}
                      onClick={() =>
                        perform(() => {
                          if (requested) {
                            try {
                              sessionStorage.setItem(
                                pendingStarter,
                                requested.id + ":" + (Date.now() + 600000),
                              );
                            } catch {
                              /* The picker remains available after login. */
                            }
                          }
                          return githubLogin(signUp ? "signup" : "signin");
                        })
                      }
                    >
                      {signUp ? "Continue with GitHub" : "Sign in with GitHub"}
                    </Button>
                    {signUp && (
                      <small>
                        Already have a PGArbor username? Sign in first and link
                        GitHub in Account security to keep your project.
                      </small>
                    )}
                    <div className="text-xs text-center text-muted-foreground">
                      or use a password
                    </div>
                  </>
                )}
                <label>
                  Username
                  <Input
                    name="username"
                    required
                    pattern={
                      signUp
                        ? String.raw`[a-zA-Z][a-zA-Z0-9_\-]{2,31}`
                        : undefined
                    }
                    autoComplete="username"
                    placeholder="alex"
                    title="3–32 characters, starting with a letter. Letters, numbers, underscores and hyphens."
                  />
                </label>
                <label>
                  Password
                  <Input
                    name="password"
                    type="password"
                    minLength={15}
                    maxLength={128}
                    autoComplete={signUp ? "new-password" : "current-password"}
                    required
                  />
                </label>
                {signUp && (
                  <small>
                    Use at least 15 characters. After signup, add a passkey and
                    save a recovery code in Account security.
                  </small>
                )}
                {seconds > 0 && (
                  <p role="status" className="text-sm text-amber-900">
                    Too many attempts. Try again in {seconds}{" "}
                    {seconds === 1 ? "second" : "seconds"}. Nothing will be
                    submitted automatically.
                  </p>
                )}
                <Button disabled={busy || seconds > 0} type="submit" size="lg">
                  {signUp ? "Create free account" : "Sign in"}
                  <ArrowRight />
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() =>
                    perform(async () => {
                      const result = await keys().signIn.passkey();
                      if (result.error)
                        throw Error("Passkey sign-in did not complete.");
                      setUser(await me());
                    })
                  }
                >
                  <Fingerprint />
                  Sign in with passkey
                </Button>
                <Button
                  type="button"
                  variant="link"
                  disabled={busy}
                  onClick={() => {
                    fail("");
                    offerCheck(false);
                    tick(Date.now());
                    setResetMode("off");
                    register(!signUp);
                  }}
                >
                  {signUp ? "Already registered? Sign in" : "Create an account"}
                </Button>
              </form>
              {!signUp && (
                <Button
                  variant="link"
                  disabled={busy}
                  onClick={() => {
                    fail("");
                    setResetMode("reset");
                  }}
                >
                  Forgot password?
                </Button>
              )}
            </>
          )}
          <a
            className="text-center text-xs underline"
            href="/privacy/"
            target="_blank"
            rel="noopener noreferrer"
          >
            Privacy and service providers ↗
          </a>
          <a className="text-center text-xs underline" href="/console/recovery">
            Check a backup without signing in
          </a>
          <a
            className="text-center text-xs underline"
            href={requested ? "/demo?template=" + requested.id : "/demo"}
          >
            {requested
              ? "Open " + requested.name + " without an account"
              : "Try the playground without an account"}
          </a>
        </section>
      </main>
    );
  return (
    <div className="min-h-dvh bg-[#f7f9f8]">
      <header className="border-b bg-white">
        <div className="mx-auto flex max-w-6xl items-center gap-3 px-4 py-3 sm:px-7">
          <Link href="/" className="brand shrink-0">
            <Image src="/icon.svg" width={26} height={26} alt="" />
            PGArbor
          </Link>
          <span className="hidden rounded-full bg-emerald-50 px-2 py-1 text-xs text-emerald-900 sm:block">
            Free preview
          </span>
          <span className="ml-auto hidden min-w-0 truncate text-xs text-muted-foreground sm:block">
            {user.username}
          </span>
          <a
            className="ml-auto text-xs font-medium text-emerald-800 sm:ml-0 lg:hidden"
            href="#workspace"
          >
            Workspace
          </a>
          <Button
            variant="ghost"
            disabled={busy}
            onClick={() =>
              perform(async () => {
                const res = await fetch(api + "/sign-out", {
                  method: "POST",
                  headers: { "content-type": "application/json" },
                  body: "{}",
                });
                if (!res.ok) throw Error("Could not sign out.");
                setUser(null);
                setResetMode("off");
                register(false);
              })
            }
          >
            <LogOut /> Sign out
          </Button>
        </div>
      </header>
      <div className="mx-auto grid max-w-6xl grid-cols-1 gap-6 px-4 py-6 sm:px-7 lg:grid-cols-[220px_1fr] lg:gap-10 lg:py-10">
        <div
          id="workspace"
          className="project-actions min-w-0 lg:row-start-1 lg:col-start-1"
        >
          <div className="grid gap-1 lg:sticky lg:top-6">
            <div className="mb-2 flex items-center gap-2 text-sm font-semibold">
              <LayoutDashboard size={16} />
              Workspace
            </div>
            {saved && !user.workplace && (
              <>
                <CloudPreviews
                  key={user.owner + ":" + saved.revision}
                  saves={user.history}
                  ref={previewDialog}
                  owner={user.owner}
                  revision={saved.revision}
                  disabled={busy}
                  enter={(item) => openPreview(user.owner, item)}
                />
                <CloudActivity
                  revision={saved.revision}
                  owner={user.owner}
                  disabled={busy}
                />
                <AccessReview
                  key={user.owner}
                  owner={user.owner}
                  disabled={busy}
                />
                <CloudIntegrations
                  owner={user.owner}
                  revision={saved.revision}
                  disabled={busy}
                  paused={!!saved.paused}
                  onChange={(paused) =>
                    setUser((current) =>
                      current?.owner === user.owner &&
                      current.project?.revision === saved.revision
                        ? {
                            ...current,
                            project: {
                              ...current.project,
                              paused: Number(paused),
                            },
                          }
                        : current,
                    )
                  }
                />
                <GithubAccess
                  owner={user.owner}
                  revision={saved.revision}
                  disabled={busy}
                />
              </>
            )}
            <CloudUsage
              key={"usage-" + user.owner}
              owner={user.owner}
              disabled={busy}
            />
            <CloudTeams
              key={"teams-" + user.owner}
              owner={user.owner}
              project={user.project}
              workplace={!!user.workplace}
              pending={user.pendingReviews ?? 0}
              edit={openShared}
              disabled={busy}
            />

            {!user.workplace && (
              <Link
                href="/pricing/#pilot"
                className="px-2.5 py-2 text-sm text-muted-foreground hover:underline"
              >
                Paid pilot interest
              </Link>
            )}
            <a
              className="flex items-center gap-2 px-2.5 py-2 text-sm text-muted-foreground hover:underline"
              href="/docs/platform/"
              target="_blank"
              rel="noreferrer"
            >
              <BookOpen size={16} />
              Platform guide <ArrowUpRight className="ml-auto" size={14} />
            </a>
          </div>
        </div>
        <main className="project-content row-start-1 grid min-w-0 content-start gap-5 lg:col-start-2">
          {error && (
            <p role="alert" className="text-sm text-red-700">
              {error}
            </p>
          )}

          {user.workplace ? (
            <section className="grid gap-3">
              <h1>{user.workplace.name}</h1>
              <p className="break-all">
                Work profile · {user.username}. Use Join &amp; review in
                Organizations &amp; teams for team access. Sign in through{" "}
                {user.workplace.slug} again after one hour.
              </p>
            </section>
          ) : saved ? (
            <>
              {requested && (
                <p className="rounded-xl border bg-white p-4 text-sm">
                  Your free project is already in use.{" "}
                  <a
                    className="underline"
                    href={"/demo?template=" + requested.id}
                    target="_blank"
                    rel="noopener"
                  >
                    Open {requested.name} in a separate playground
                  </a>{" "}
                  to keep your project unchanged.
                </p>
              )}
              <ProjectOverview
                key={user.owner + ":" + saved.revision}
                owner={user.owner}
                saved={saved}
                disabled={busy}
                read={async () => (await project(user, "GET")).arrayBuffer()}
                browser={(branch) =>
                  void perform(() => enter(user, undefined, branch))
                }
                cloud={(branch) => void perform(() => openCloud(user, branch))}
              />
              <ProjectImport
                key={"import-" + user.owner + ":" + saved.revision}
                username={user.username}
                project={saved.name}
                owner={user.owner}
                revision={saved.revision}
                disabled={busy}
                perform={perform}
                openPreview={(item) => openPreview(user.owner, item)}
              />
              <TokenAccess
                key={"sql-" + user.owner}
                app
                owner={user.owner}
                revision={saved.revision}
                disabled={busy}
              />
              {restored === saved.revision && (
                <p className="text-sm text-emerald-800" role="status">
                  Restored all branches. Your previous database is in save
                  history.
                </p>
              )}
              {verified?.owner === user.owner &&
                verified.revision === saved.revision && (
                  <p role="status">
                    {verified.imported
                      ? "Imported and verified against your file."
                      : "Restored and verified against your backup."}
                  </p>
                )}
              <section className="grid min-w-0 gap-3 rounded-xl border bg-white p-4 sm:p-5">
                <div>
                  <h2 className="font-semibold">Recovery</h2>
                  <p className="text-xs text-muted-foreground">
                    Protect every branch with an encrypted backup or return to a
                    previous save.
                  </p>
                </div>
                <CloudBackup
                  key={user.owner + ":" + saved.revision}
                  owner={user.owner}
                  revision={saved.revision}
                  source={saved.name + "-" + saved.revision}
                  projectName={saved.name}
                  openPreview={(item) => openPreview(user.owner, item)}
                  replace={(backup) => restoreBackup(user, saved.name, backup)}
                  read={async () => (await project(user, "GET")).arrayBuffer()}
                  disabled={busy}
                  perform={perform}
                />
                <details className="text-sm border-y py-3">
                  <summary className="cursor-pointer font-medium">
                    <History className="inline mr-1" size={16} />
                    Save history ({user.history.length})
                  </summary>
                  <p className="text-xs text-muted-foreground my-3">
                    Keep the two previous saves across all branches. Saving an
                    unchanged file skips history.
                  </p>
                  <ol className="grid gap-3">
                    {user.history.map((item, i) => (
                      <li className="grid gap-1" key={item.revision}>
                        <strong>
                          {i === 0 ? "Previous save" : "Older save"} ·{" "}
                          {Math.ceil(item.bytes / 1024)} KiB
                        </strong>
                        <span className="text-xs text-muted-foreground">
                          Revision {item.revision} · {item.updated} UTC
                        </span>
                        <div className="flex flex-wrap gap-2 mt-1">
                          <Button
                            size="sm"
                            disabled={busy}
                            onClick={() =>
                              perform(() =>
                                version(user, item.revision, "compare"),
                              )
                            }
                          >
                            Compare
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            disabled={busy}
                            onClick={() =>
                              previewDialog.current?.openFrom(item.revision)
                            }
                          >
                            Copy to preview
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            disabled={busy}
                            onClick={() =>
                              perform(() =>
                                version(user, item.revision, "download"),
                              )
                            }
                          >
                            <Download />
                            Download
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            disabled={busy}
                            onClick={() =>
                              perform(() =>
                                version(user, item.revision, "restore"),
                              )
                            }
                          >
                            <Undo2 />
                            Restore
                          </Button>
                        </div>
                        {comparison?.owner === user.owner &&
                          comparison.head === saved.revision &&
                          comparison.source === item.revision && (
                            <HistoryReview
                              key={item.revision}
                              {...comparison}
                              close={() => compare(undefined)}
                            />
                          )}
                      </li>
                    ))}
                  </ol>
                </details>
              </section>
            </>
          ) : (
            <section className="grid gap-5 rounded-xl border bg-white p-5 sm:p-7">
              <div>
                <h1>Create a project</h1>
                <p className="mt-1 text-sm text-muted-foreground">
                  Start empty or choose sample data. Subscriptions, Deployments
                  and Fulfillment open on a preview branch with an unchanged
                  copy on main.
                </p>
              </div>
              <form
                className="grid gap-4"
                onSubmit={(e) => {
                  e.preventDefault();
                  const data = new FormData(e.currentTarget);
                  void perform(async () => {
                    const name = String(data.get("name")).trim();
                    const id = data.get("template");
                    const template = starters.find((item) => item.id === id);
                    if (!template && id !== "blank" && id !== "festival")
                      throw Error("Choose a starter database.");
                    const branch = template ? "preview" : "main";
                    const image = await createImage(id === "blank", template);
                    const res = await project(user, "PUT", name, image);
                    const revision = Number(res.headers.get("x-revision"));
                    if (data.get("editor") === "hosted") {
                      const account = await me();
                      setUser(account);
                      if (
                        !account ||
                        account.owner !== user.owner ||
                        account.project?.revision !== revision
                      )
                        throw Error(
                          "Project created but the session or revision changed. Refresh Projects.",
                        );
                      await openCloud(account, branch, template);
                      return;
                    }
                    await enter(
                      {
                        ...user,
                        project: {
                          name,
                          revision,
                          updated: "",
                          bytes: image.byteLength,
                        },
                      },
                      image,
                      branch,
                      template,
                    );
                  });
                }}
              >
                <label>
                  Project name
                  <Input
                    required
                    name="name"
                    defaultValue={requested?.name}
                    placeholder="My first database"
                    maxLength={48}
                    pattern="[a-zA-Z0-9][a-zA-Z0-9 ._\-]{0,47}"
                  />
                </label>
                <label>
                  Start with
                  <select
                    name="template"
                    defaultValue={requested?.id ?? "blank"}
                  >
                    <option value="blank">Empty database</option>
                    <option value="festival">Canopy Festival · 4 tables</option>
                    {starters.map((item) => (
                      <option key={item.id} value={item.id}>
                        {item.name} · {item.tables.length}{" "}
                        {item.tables.length === 1 ? "table" : "tables"}
                      </option>
                    ))}
                  </select>
                </label>
                <label>
                  Open in
                  <select
                    name="editor"
                    defaultValue={requested ? "hosted" : "browser"}
                  >
                    <option value="browser">
                      Browser editor · save manually
                    </option>
                    <option value="hosted">
                      Cloud SQL · run on the server
                    </option>
                  </select>
                </label>
                <Button type="submit" disabled={busy}>
                  Create project <ArrowRight />
                </Button>
              </form>

              <ProjectImport
                key={"import-" + user.owner}
                username={user.username}
                project={null}
                disabled={busy}
                perform={perform}
                create={(name, file) => restoreBackup(user, name, file, true)}
              />
              {!user.workplace && !saved && (
                <CloudBackup
                  key={"restore-" + user.owner}
                  source={null}
                  disabled={busy}
                  perform={perform}
                  restore={(name, backup) => restoreBackup(user, name, backup)}
                />
              )}
            </section>
          )}
          <p className="text-xs text-muted-foreground">
            Free preview · One private project up to 1 MiB. Use test data only.{" "}
            <a className="underline" href="/console/recovery">
              Check a backup locally
            </a>
          </p>
        </main>
        <section className="project-content grid min-w-0 gap-4 lg:col-start-2">
          <div className="grid min-w-0 gap-3 rounded-xl border bg-white p-4">
            <h2 className="font-semibold">Account settings</h2>
            <small className="break-all">Signed in as {user.username}</small>
            {user.username.startsWith("gh.") && (
              <small>
                Use Account security to add a password for {user.username}{" "}
                before connecting workflows or deleting your account.
              </small>
            )}
            {!user.workplace && (
              <AccountSecurity
                key={user.owner}
                owner={user.owner}
                busy={busy}
                perform={perform}
                add={async (name) => {
                  const result = await keys().passkey.addPasskey({ name });
                  if (result.error)
                    throw Error(
                      "Passkey registration did not complete. Sign in again and retry.",
                    );
                }}
              />
            )}

            {!user.workplace && (
              <AccountRecords
                key={"records-" + user.owner}
                owner={user.owner}
                username={user.username}
                busy={busy}
                perform={perform}
              />
            )}
            <a
              className="text-sm underline"
              href="/trust/deletion/"
              target="_blank"
              rel="noopener noreferrer"
            >
              What gets deleted and how to keep a backup ↗
            </a>
            <div className="flex flex-wrap items-center justify-between gap-4 border-t pt-3 text-sm text-red-800">
              {saved && !user.workplace && (
                <Button
                  disabled={busy}
                  variant="destructive"
                  onClick={() =>
                    perform(async () => {
                      if (
                        confirm(
                          "Delete your cloud database, all branches, previews, project grants, activity, saved queries, save history and protected checkpoint? Your account and team memberships remain. This cannot be undone.",
                        )
                      ) {
                        await project(user, "DELETE");
                        setUser(await me());
                      }
                    })
                  }
                >
                  Delete cloud copy
                </Button>
              )}
              {user.workplace ? (
                <Button
                  variant="outline"
                  disabled={busy}
                  onClick={() =>
                    void perform(async () => {
                      if (
                        !confirm(
                          "Delete this work profile and leave its teams? Returning will require a new invitation.",
                        )
                      )
                        return;
                      const res = await fetch(api + "/leave-workplace", {
                        method: "POST",
                        headers: {
                          "content-type": "application/json",
                          "x-workspace-owner": user.owner,
                        },
                        body: "{}",
                      });
                      if (!res.ok)
                        throw Error(
                          "Sign in again and remove your profile within ten minutes.",
                        );
                      setUser(null);
                    })
                  }
                >
                  Delete work profile
                </Button>
              ) : (
                <AccountRemoval
                  key={user.owner}
                  owner={user.owner}
                  username={user.username}
                  busy={busy}
                  perform={perform}
                  deleted={() => {
                    setUser(null);
                    register(true);
                  }}
                />
              )}
            </div>
          </div>
        </section>
      </div>
    </div>
  );
}
