// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState, useEffect } from "react";
import { createAuthClient } from "better-auth/react";
import { passkeyClient } from "@better-auth/passkey/client";
import Image from "next/image";
import {
  Database,
  Fingerprint,
  ArrowRight,
  History,
  Download,
  Undo2,
} from "lucide-react";
import { WorkplaceLogin } from "./workplace-login";
import { githubLogin } from "./github-login";
import { AccountSecurity } from "./account-security";
import { CloudTeams, type SharedProject } from "./cloud-teams";
import { CloudPreviews, type Preview } from "./cloud-previews";
import CloudSql, { execute } from "./cloud-sql";
import Console from "./console";
import { GithubAccess } from "./github-access";
import TokenAccess from "./token-access";
import CloudBackup from "./cloud-backup";
import { digest } from "./review-origin";
import CloudUsage from "./cloud-usage";
import CloudActivity from "./cloud-activity";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
type Project = {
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
  name: string;
  image: ArrayBuffer;
  save: (data: ArrayBuffer) => Promise<void>;
  leave: () => void;
};
const api = "/api/free";
function keys() {
  return createAuthClient({
    baseURL: location.origin + api,
    plugins: [passkeyClient()],
  });
}
async function me(): Promise<Account | null> {
  const res = await fetch(api + "/me", { cache: "no-store" });
  if (res.status === 401) return null;
  if (!res.ok) throw Error("Could not load your account. Try again.");
  return res.json();
}
async function project(
  user: Account,
  method: string,
  name = "",
  image?: ArrayBuffer,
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
      "The cloud copy changed. Download your edits using Download .pga before reopening.",
    );
  if (result.status === 413)
    throw Error(
      "Free projects are limited to 1 MiB. Save a local copy using Download .pga.",
    );
  if (!result.ok)
    throw Error("Could not access your project. Check your session and retry.");
  return result;
}
async function createImage(blank: boolean): Promise<ArrayBuffer> {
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
      worker.postMessage({ start: true, blank });
    });
  } finally {
    worker.terminate();
  }
}
export default function FreeWorkspace() {
  const [preview, setPreview] = useState<Preview>();
  const [shared, setShared] = useState<SharedProject>();
  const [cloudSql, setSql] = useState<Awaited<ReturnType<typeof execute>>>();
  const [user, setUser] = useState<Account | null>(null);
  const [busy, setBusy] = useState(true);
  const [error, fail] = useState("");
  const [verified, setVerified] = useState<number>();
  const [restored, setRestored] = useState<number>();
  const [sso, enableSso] = useState(false);
  const [github, enableGithub] = useState(false);
  const [signUp, register] = useState(true);
  const [workspace, open] = useState<Cloud | null>(null);

  useEffect(() => {
    let alive = true;
    fetch(api + "/providers", { cache: "no-store" })
      .then(async (res) => {
        if (res.ok) {
          const data = await res.json();
          if (alive) {
            enableGithub(data.github === true);
            enableSso(data.sso === true);
          }
        }
      })
      .catch(() => {});
    me()
      .then((data) => {
        if (alive) {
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
        if (alive) fail("Could not load your account. Refresh to retry.");
      })
      .finally(() => {
        if (alive) setBusy(false);
      });
    return () => {
      alive = false;
    };
  }, []);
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
  async function version(account: Account, source: number, restore: boolean) {
    if (!account.project) return;
    if (
      restore &&
      !confirm(
        "Restore every branch from this save? Active editors will still have access. Your current database will move into history. The oldest previous save may expire.",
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
    const link = document.createElement("a");
    link.href = URL.createObjectURL(await res.blob());
    link.download = account.project.name + "-" + source + ".pga";
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 5000);
  }
  async function enter(account: Account, initial?: ArrayBuffer) {
    if (!account.project)
      throw Error("Project unavailable. Refresh and retry.");
    const image =
      initial ?? (await (await project(account, "GET")).arrayBuffer());
    let current = account;
    const name = account.project.name;
    open({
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
  if (user && cloudSql && (shared || user.project))
    return (
      <CloudSql
        owner={user.owner}
        name={shared?.name ?? user.project!.name}
        shared={shared}
        preview={preview}
        initial={cloudSql}
      />
    );
  if (workspace)
    return <Console cloud={workspace} identity={null} pilot={false} />;
  const saved = user?.project;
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
        <h1>
          {user?.workplace
            ? user.workplace.name
            : user
              ? saved
                ? "Your project"
                : "Create a project"
              : signUp
                ? "Create your account"
                : "Welcome back"}
        </h1>
        <p className="text-sm text-muted-foreground">
          {user?.workplace ? (
            <span className="break-all">
              Work profile · {user.username}. Use Join &amp; review for team
              access. Sign in through {user.workplace.slug} again after one
              hour.
            </span>
          ) : (
            <>
              {user ? "Signed in as " + user.username + ". " : ""}One private
              database, up to 1 MiB across branches. Run SQL in your browser or
              on the saved branch with Cloud SQL. Use test data only.
            </>
          )}
        </p>
        {error && (
          <p role="alert" className="text-sm text-red-700">
            {error}
          </p>
        )}
        {!user && sso && <WorkplaceLogin busy={busy} perform={perform} />}
        {!user ? (
          <form
            className="grid gap-4"
            onSubmit={(e) => {
              e.preventDefault();
              const data = new FormData(e.currentTarget);
              void perform(async () => {
                const res = await fetch(
                  api + (signUp ? "/sign-up/email" : "/sign-in/email"),
                  {
                    method: "POST",
                    headers: { "Content-Type": "application/json" },
                    body: JSON.stringify({
                      username: String(data.get("username")).toLowerCase(),
                      password: data.get("password"),
                    }),
                  },
                );
                if (!res.ok)
                  throw Error(
                    res.status === 429
                      ? "Too many attempts. Wait a minute."
                      : signUp
                        ? "Could not register. Try another username or try again later."
                        : "Check your username and password.",
                  );
                const account = await me();
                if (!account) throw Error("Enable cookies and try signing in.");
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
                    perform(() => githubLogin(signUp ? "signup" : "signin"))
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
                  signUp ? String.raw`[a-zA-Z][a-zA-Z0-9_\-]{2,31}` : undefined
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
                Use at least 15 characters. Save your password and add a passkey
                after signup. Email recovery is unavailable.
              </small>
            )}
            <Button disabled={busy} type="submit" size="lg">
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
              onClick={() => {
                fail("");
                register(!signUp);
              }}
            >
              {signUp ? "Already registered? Sign in" : "Create an account"}
            </Button>
          </form>
        ) : (
          <>
            {user.workplace ? null : saved ? (
              <div className="grid gap-3 rounded-xl border p-4">
                <b className="break-all flex gap-2">
                  <Database size={18} />
                  {saved.name}
                </b>
                <small>
                  {Math.ceil(saved.bytes / 1024)} KiB · Saved {saved.updated}{" "}
                  UTC
                </small>
                <Button
                  disabled={busy}
                  onClick={() => perform(() => enter(user))}
                >
                  Open database
                  <ArrowRight />
                </Button>
                <Button
                  variant="outline"
                  disabled={busy}
                  onClick={() =>
                    perform(async () => {
                      const data = await execute(user.owner, saved.revision);
                      if (data.error) throw Error(data.error);
                      setSql(data);
                    })
                  }
                >
                  Cloud SQL
                </Button>
                <TokenAccess
                  key={"sql-" + user.owner}
                  app
                  owner={user.owner}
                  revision={saved.revision}
                  disabled={busy}
                />
                <CloudPreviews
                  owner={user.owner}
                  revision={saved.revision}
                  disabled={busy}
                  enter={async (item) => {
                    const data = await execute(
                      user.owner,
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
                  }}
                />
                <CloudActivity
                  revision={saved.revision}
                  owner={user.owner}
                  disabled={busy}
                />
                <GithubAccess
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
                {verified === saved.revision && (
                  <p role="status">
                    Restored and verified against your backup.
                  </p>
                )}
                <CloudBackup
                  key={user.owner + ":" + saved.revision}
                  owner={user.owner}
                  revision={saved.revision}
                  source={saved.name + "-" + saved.revision}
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
                          {item.updated} UTC
                        </span>
                        <div className="flex flex-wrap gap-2 mt-1">
                          <Button
                            size="sm"
                            variant="outline"
                            disabled={busy}
                            onClick={() =>
                              perform(() => version(user, item.revision, false))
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
                              perform(() => version(user, item.revision, true))
                            }
                          >
                            <Undo2 />
                            Restore
                          </Button>
                        </div>
                      </li>
                    ))}
                  </ol>
                </details>
                <Button
                  disabled={busy}
                  variant="ghost"
                  onClick={() =>
                    perform(async () => {
                      if (
                        confirm(
                          "Delete your cloud database, all branches, save history and protected checkpoint? This cannot be undone.",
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
              </div>
            ) : (
              <form
                className="grid gap-4"
                onSubmit={(e) => {
                  e.preventDefault();
                  const data = new FormData(e.currentTarget);
                  void perform(async () => {
                    const name = String(data.get("name")).trim();
                    const image = await createImage(
                      data.get("template") === "blank",
                    );
                    const res = await project(user, "PUT", name, image);
                    await enter(
                      {
                        ...user,
                        project: {
                          name,
                          revision: Number(res.headers.get("x-revision")),
                          updated: "",
                          bytes: image.byteLength,
                        },
                      },
                      image,
                    );
                  });
                }}
              >
                <label>
                  Project name
                  <Input
                    required
                    name="name"
                    placeholder="My first database"
                    maxLength={48}
                    pattern="[a-zA-Z0-9][a-zA-Z0-9 ._\-]{0,47}"
                  />
                </label>
                <label>
                  Start with
                  <select name="template">
                    <option value="blank">Empty database</option>
                    <option value="festival">Canopy Festival · 4 tables</option>
                  </select>
                </label>
                <Button type="submit" disabled={busy}>
                  Create project <ArrowRight />
                </Button>
              </form>
            )}
            {!user.workplace && !saved && (
              <CloudBackup
                key={"restore-" + user.owner}
                source={null}
                disabled={busy}
                perform={perform}
                restore={async (name, backup) => {
                  const result = await project(user, "PUT", name, backup.image);
                  const revision = Number(result.headers.get("x-revision"));
                  const latest = await me();
                  setUser(latest);
                  if (
                    !latest ||
                    latest.owner !== user.owner ||
                    latest.project?.revision !== revision
                  )
                    throw Error(
                      "Project created but the session or revision changed. Refresh Projects to check it.",
                    );
                  const bytes = await (
                    await project(latest, "GET")
                  ).arrayBuffer();
                  if ((await digest(bytes)) !== backup.hash)
                    throw Error(
                      "The saved bytes differ from your backup. Keep your original file and check Projects.",
                    );
                  setVerified(revision);
                }}
              />
            )}
            {user.username.startsWith("gh.") && (
              <small>
                Use Account security to add a password for {user.username}{" "}
                before connecting workflows or deleting your account.
              </small>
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
              edit={async (access) => {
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
              }}
              disabled={busy}
            />
            {!user.workplace && (
              <AccountSecurity
                key={user.owner}
                owner={user.owner}
                busy={busy}
                perform={perform}
                add={async () => {
                  const result = await keys().passkey.addPasskey();
                  if (result.error)
                    throw Error(
                      "Passkey registration did not complete. Sign in again and retry.",
                    );
                }}
              />
            )}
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
                  register(false);
                })
              }
            >
              Sign out
            </Button>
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
              <details className="text-sm">
                <summary>Delete account</summary>
                <form
                  className="mt-3 grid gap-3"
                  onSubmit={(event) => {
                    event.preventDefault();
                    const password = new FormData(event.currentTarget).get(
                      "password",
                    );
                    if (
                      !confirm(
                        "Delete this account, your organization, its work profiles, memberships and every cloud branch? Existing teammate copies remain.",
                      )
                    )
                      return;
                    void perform(async () => {
                      const response = await fetch(api + "/delete-user", {
                        method: "POST",
                        headers: { "content-type": "application/json" },
                        body: JSON.stringify({ password }),
                      });
                      if (!response.ok)
                        throw Error(
                          "Could not delete this account. Check your password.",
                        );
                      setUser(null);
                      register(true);
                    });
                  }}
                >
                  <label>
                    Confirm password
                    <Input
                      required
                      type="password"
                      autoComplete="current-password"
                      name="password"
                    />
                  </label>
                  <Button variant="destructive" type="submit" disabled={busy}>
                    Delete account permanently
                  </Button>
                </form>
              </details>
            )}
          </>
        )}
        <a className="text-center text-xs underline" href="/console/recovery">
          Check a backup without signing in
        </a>
        <a className="text-center text-xs underline" href="/demo">
          Try the playground without an account
        </a>
      </section>
    </main>
  );
}
