// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { setTimeout as sleep } from "node:timers/promises";

// Keep each context alive through a rate-limit window. A failed deletion
// must not prevent cleanup of the other disposable accounts.
export async function cleanup(clients, origin, password) {
  const results = await Promise.allSettled(
    clients.map(async (ctx) => {
      const remove = () =>
        ctx.request.post("/api/free/delete-user", {
          headers: origin,
          data: { password },
        });
      let result = await remove();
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
