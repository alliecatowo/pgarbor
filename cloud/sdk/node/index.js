// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { env } from "node:process";

export class CloudError extends Error {
  constructor(status) {
    super("PGArbor SQL HTTP " + status);
    this.name = "CloudError";
    this.status = status;
  }
}

export class Client {
  #token;
  constructor(token = env.PGARBOR_SQL_TOKEN) {
    if (typeof token !== "string" || !/^pgas_[0-9a-f]{64}$/.test(token))
      throw new Error("Missing or invalid PGArbor SQL token");
    this.#token = token;
  }

  query(sql, options) {
    return this.#execute(sql, options);
  }

  save(sql, revision, options) {
    if (!Number.isSafeInteger(revision) || revision < 1)
      throw new TypeError("Expected a positive project revision");
    return this.#execute(sql, options, revision);
  }

  async #execute(sql, { branch = "main", params } = {}, revision) {
    if (
      params !== undefined &&
      (!Array.isArray(params) ||
        Array.from(params).some((v) => v !== null && typeof v !== "string"))
    )
      throw new TypeError("Expected text or null parameters");
    const response = await fetch("https://pgarbor.vercel.app/api/free/sql", {
      method: "POST",
      headers: {
        authorization: "Bearer " + this.#token,
        "content-type": "application/json",
      },
      body: JSON.stringify({
        sql,
        branch,
        params,
        save: revision !== undefined,
        revision,
      }),
      redirect: "error",
      signal: AbortSignal.timeout(20000),
    });
    if (response.status !== 200) {
      await response.body?.cancel();
      throw new CloudError(response.status);
    }
    return response.json();
  }
}
