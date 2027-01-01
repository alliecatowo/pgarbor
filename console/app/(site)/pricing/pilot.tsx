// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import plans from "@/lib/plans.json";
import Link from "next/link";

const useCases = {
  previews: "Pull request previews",
  agents: "Coding agents",
  recovery: "Backups and recovery",
  teams: "Shared development environments",
};
type Interest = {
  version: string;
  plan: keyof typeof plans;
  term: "month" | "year";
  workflow: keyof typeof useCases;
  cents: number;
};
type Account = { owner: string; username: string; workplace?: unknown };
const endpoint = "/api/free/pilot-interest";
async function preference(
  owner: string,
  body?: object,
): Promise<Interest | null> {
  const res = await fetch(endpoint, {
    method: body ? "POST" : "GET",
    headers: {
      "x-workspace-owner": owner,
      ...(body ? { "content-type": "application/json" } : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
    redirect: "error",
    cache: "no-store",
    signal: AbortSignal.timeout(15000),
  });
  if (!res.ok) throw Error();
  return (await res.json()).interest;
}
const label = (item: Interest) =>
  (item.plan === "builder" ? "Builder" : "Team") +
  " · $" +
  item.cents / 100 +
  "/" +
  item.term +
  " · " +
  useCases[item.workflow];
export default function Pilot() {
  const [user, account] = useState<Account | null>();
  const [saved, set] = useState<Interest | null>(null);
  const [busy, lock] = useState(false);
  const [message, status] = useState("");
  const [failed, fail] = useState(false);
  async function check() {
    if (busy) return;
    lock(true);
    fail(false);
    status("");
    account(undefined);
    set(null);
    try {
      const res = await fetch("/api/free/me", {
        redirect: "error",
        cache: "no-store",
        signal: AbortSignal.timeout(15000),
      });
      if (res.status === 401) {
        account(null);
        return;
      }
      if (!res.ok) throw Error();
      const current: Account = await res.json();
      if (!current.workplace) set(await preference(current.owner));
      account(current);
    } catch {
      fail(true);
    } finally {
      lock(false);
    }
  }
  async function change(data?: FormData) {
    if (!user || busy) return;
    lock(true);
    fail(false);
    status("");
    try {
      const version = saved?.version ?? null;
      let body: object = { action: "withdraw", version };
      if (data) {
        const plan = data.get("plan") as Interest["plan"];
        const term = data.get("term") as Interest["term"];
        body = {
          action: "save",
          version,
          plan,
          term,
          workflow: data.get("workflow"),
          cents: plans[plan][term],
        };
      }
      const result = await preference(user.owner, body);
      set(result);
      status(
        result
          ? "Interest saved. Your plan hasn’t changed."
          : "Interest withdrawn.",
      );
    } catch {
      fail(true);
      account(undefined);
      set(null);
    } finally {
      lock(false);
    }
  }
  return (
    <section
      className="local scroll-mt-24"
      id="pilot"
      aria-label="Paid pilot interest"
    >
      <div className="grid min-w-0 w-full gap-3 text-sm">
        <strong className="text-xl">Would you pay for a pilot?</strong>
        <p>
          Tell us which proposed price and workflow you’d consider. This is
          optional. No charge, subscription, email signup or change to your free
          limits.
        </p>
        {failed && (
          <p role="alert">
            Couldn’t confirm the latest preference. Check your account again.
            Refresh this page if the catalog changed.
          </p>
        )}
        {user === null || user?.workplace ? (
          <p>
            <a href="/console" target="_blank" rel="noopener">
              Sign in with a personal account ↗
            </a>{" "}
            and return here to check again.
          </p>
        ) : (
          user && (
            <>
              <p className="break-all">
                Personal account · <strong>{user.username}</strong>
              </p>
              {saved && <strong>Saved · {label(saved)}</strong>}
              <form
                className="grid gap-3"
                key={saved?.version ?? "new"}
                onSubmit={(e) => {
                  e.preventDefault();
                  void change(new FormData(e.currentTarget));
                }}
              >
                <div className="grid gap-3 md:grid-cols-3">
                  <label className="grid min-w-0 gap-1">
                    Proposed plan
                    <select
                      className="min-w-0 rounded-lg border bg-white p-2"
                      required
                      name="plan"
                      disabled={busy}
                      defaultValue={saved?.plan ?? ""}
                    >
                      <option disabled value="">
                        Choose a plan
                      </option>
                      {(["builder", "team"] as const).map((id) => (
                        <option key={id} value={id}>
                          {id === "builder" ? "Builder" : "Team"} · $
                          {plans[id].month / 100}/mo or ${plans[id].year / 100}
                          /yr
                        </option>
                      ))}
                    </select>
                  </label>
                  <label className="grid min-w-0 gap-1">
                    Billing preference
                    <select
                      className="min-w-0 rounded-lg border bg-white p-2"
                      required
                      name="term"
                      disabled={busy}
                      defaultValue={saved?.term ?? ""}
                    >
                      <option disabled value="">
                        Choose a term
                      </option>
                      <option value="month">Monthly</option>
                      <option value="year">Annual</option>
                    </select>
                  </label>
                  <label className="grid min-w-0 gap-1">
                    Main workflow
                    <select
                      className="min-w-0 rounded-lg border bg-white p-2"
                      required
                      name="workflow"
                      disabled={busy}
                      defaultValue={saved?.workflow ?? ""}
                    >
                      <option disabled value="">
                        Choose a workflow
                      </option>
                      {Object.entries(useCases).map(([key, title]) => (
                        <option key={key} value={key}>
                          {title}
                        </option>
                      ))}
                    </select>
                  </label>
                </div>
                <p>
                  We store one choice with your account, including the displayed
                  price and update time, to assess demand. Withdraw here or
                  delete your account to remove it.{" "}
                  <Link href="/trust/data/">Data handling →</Link>
                </p>
                <div className="flex flex-wrap gap-3">
                  <button type="submit" className="cta" disabled={busy}>
                    {saved ? "Update interest" : "Save interest"}
                  </button>
                  {saved && (
                    <button
                      type="button"
                      className="underline"
                      disabled={busy}
                      onClick={() => void change()}
                    >
                      Withdraw interest
                    </button>
                  )}
                </div>
              </form>
            </>
          )
        )}
        <span role="status">{busy ? "Checking…" : message}</span>
        <button
          className="justify-self-start font-medium underline"
          disabled={busy}
          onClick={check}
        >
          {user === undefined && !failed
            ? "Manage pilot interest"
            : "Check account again"}
        </button>
      </div>
    </section>
  );
}
