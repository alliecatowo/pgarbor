// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { Building2 } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

export function WorkplaceLogin({
  busy,
  perform,
}: {
  busy: boolean;
  perform: (action: () => Promise<void>) => Promise<void>;
}) {
  return (
    <details className="text-sm rounded-xl border p-3">
      <summary className="cursor-pointer font-semibold">
        <Building2 className="inline mr-2" size={16} />
        Sign in with SSO
      </summary>
      <form
        className="mt-3 grid gap-3"
        onSubmit={(event) => {
          event.preventDefault();
          const slug = String(new FormData(event.currentTarget).get("slug"))
            .trim()
            .toLowerCase();
          void perform(async () => {
            if (!/^[a-z][a-z-]{1,30}[a-z]$/.test(slug))
              throw Error("Check the sign-in code with your organization.");
            const result = await fetch("/api/free/login/sso-" + slug, {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: "{}",
            });
            if (!result.ok)
              throw Error(
                result.status === 429
                  ? "Wait a minute before retrying."
                  : "Check your sign-in code or contact your organization administrator.",
              );
            const url = new URL((await result.json()).url);
            if (
              url.protocol !== "https:" ||
              url.searchParams.get("redirect_uri") !==
                location.origin + "/api/free/callback/sso-" + slug
            )
              throw Error("Unexpected sign-in destination.");
            location.assign(url.href);
          });
        }}
      >
        <label>
          Organization sign-in code
          <Input
            required
            name="slug"
            maxLength={32}
            autoComplete="off"
            placeholder="orchard"
          />
        </label>
        <small>
          Creates a separate work profile on your first visit. Ask the project
          owner for a team invitation after signing in.
        </small>
        <Button disabled={busy} type="submit">
          Continue to organization
        </Button>
      </form>
    </details>
  );
}
