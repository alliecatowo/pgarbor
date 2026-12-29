// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { ShieldCheck } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

export type Protection = { branch: string; id?: string };

export function BranchProtection({
  owner,
  revision,
  branch,
  branches,
  rules,
  busy,
  update,
}: {
  owner: string;
  revision: number;
  branch: string;
  branches: string[];
  rules: Protection[];
  busy: boolean;
  update: (rules: Protection[]) => void;
}) {
  const [open, toggle] = useState(false);
  const [selected, select] = useState(branch);
  const [error, fail] = useState("");
  const [pending, lock] = useState(false);
  const rule = rules.find((r) => r.branch === selected);
  const choices = Array.from(
    new Set([...branches, ...rules.map((r) => r.branch)]),
  );
  const valid = /^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(selected);
  async function save(password: FormDataEntryValue | null) {
    lock(true);
    fail("");
    try {
      const response = await fetch("/api/free/branch-protection", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "x-workspace-owner": owner,
          "x-revision": String(revision),
        },
        body: JSON.stringify({
          branch: selected,
          password,
          action: rule ? "remove" : "protect",
          id: rule?.id,
        }),
      });
      if (!response.ok) {
        fail(
          response.status === 403
            ? "Check your password. GitHub users can set one in Account security."
            : response.status === 429
              ? "Wait a minute before trying again."
              : "Project or rules changed. Load schema to refresh, or reopen Cloud SQL.",
        );
        return;
      }
      update((await response.json()).protections);
      toggle(false);
    } catch {
      fail(
        "Could not confirm the change. Load schema to check the current rules.",
      );
    } finally {
      lock(false);
    }
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={busy || pending}
        onClick={() => {
          select(branch);
          fail("");
          toggle(true);
        }}
      >
        <ShieldCheck />
        Branch protection
      </Button>
      <Dialog
        open={open}
        onOpenChange={(v) => {
          if (!pending) toggle(v);
        }}
      >
        <DialogContent className="max-h-[88dvh] overflow-y-auto sm:max-w-md">
          <DialogHeader>
            <DialogTitle>Branch protection</DialogTitle>
            <DialogDescription>
              Only you can save changes or snapshots on a protected branch.
              Editors can still fork it. Apps and editors can run SQL and read
              results.
            </DialogDescription>
          </DialogHeader>
          <form
            className="grid min-w-0 gap-3 text-sm"
            onSubmit={(e) => {
              e.preventDefault();
              const form = new FormData(e.currentTarget);
              e.currentTarget.reset();
              void save(form.get("password"));
            }}
          >
            <label className="grid gap-1">
              Branch to manage
              <select
                className="min-w-0 w-full rounded-md border p-2"
                disabled={pending}
                value={selected}
                onChange={(e) => {
                  select(e.target.value);
                  fail("");
                }}
              >
                {choices.map((name) => (
                  <option key={name} value={name}>
                    {name}
                    {rules.some((r) => r.branch === name) ? " · Protected" : ""}
                    {!branches.includes(name) ? " · Missing" : ""}
                  </option>
                ))}
              </select>
            </label>
            <p className="rounded-lg border bg-muted p-3 break-words">
              {rule
                ? "Removing protection lets existing editors and writable app grants save to this branch again."
                : "Protection applies to existing grants and follows this name through restores and replacements."}
            </p>
            <p className="text-muted-foreground">
              Owner saves, whole-file replacements and independent previews
              remain available.
            </p>
            <label>
              Confirm owner password
              <Input
                disabled={pending}
                name="password"
                type="password"
                autoComplete="current-password"
                required
              />
            </label>
            {error && <p role="alert">{error}</p>}
            {!valid && (
              <p role="alert">
                Choose a branch with a supported Cloud SQL name.
              </p>
            )}
            {!rule && rules.length >= 32 && (
              <p role="alert">
                Remove a rule before protecting more than 32 branches.
              </p>
            )}
            <Button
              disabled={
                !valid || pending || busy || (!rule && rules.length >= 32)
              }
              type="submit"
            >
              {rule ? "Remove protection" : "Protect branch"}
            </Button>
          </form>
        </DialogContent>
      </Dialog>
    </>
  );
}
