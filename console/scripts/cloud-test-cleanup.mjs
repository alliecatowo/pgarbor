// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { setTimeout as sleep } from "node:timers/promises";

// Keep each context alive through a rate-limit window. A failed deletion
// must not prevent cleanup of the other disposable accounts.
export async function cleanup(clients, origin, password) {
  const results = await Promise.allSettled(
    clients.map(async (ctx) => {
      const remove = async () => {
        const me = await ctx.request.get("/api/free/me");
        if (!me.ok()) return me;
        const { owner } = await me.json();
        const headers = { ...origin, "x-workspace-owner": owner };
        const review = await ctx.request.get("/api/free/security/removal", {
          headers,
        });
        if (!review.ok()) return review;
        const { guard } = await review.json();
        return ctx.request.post("/api/free/delete-user", {
          headers,
          data: { password, guard },
        });
      };
      let result = await remove();
      // Removing another disposable account can also remove a shared membership.
      for (let i = 1; i < clients.length && result.status() === 409; i++)
        result = await remove();
      if (result.status() === 429) {
        console.log("Test deletion rate limited. Retrying after one minute.");
        await sleep(61000);
        result = await remove();
      }
      console.log("Test account deletion", result.status());
      if (!result.ok())
        throw Error("Account deletion failed with HTTP " + result.status());
    }),
  );
  if (results.some((x) => x.status === "rejected"))
    throw Error("Incomplete test account cleanup");
}
