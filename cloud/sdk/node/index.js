// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { env } from "node:process";

export class CloudError extends Error {
  constructor(status) {
    super("PGArbor SQL HTTP " + status);
    this.name = "CloudError";
    this.status = status;
  }
}

const federated = Symbol();
export class Client {
  #token;
  static vercel(audience, provider) {
    if (
      typeof audience !== "string" ||
      !/^https:\/\/pgarbor\.vercel\.app\/api\/free\/sql\/[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(
        audience,
      ) ||
      typeof provider !== "function"
    )
      throw new TypeError("Invalid PGArbor audience or provider");
    return new Client(async () => {
      try {
        const token = await provider({ audience });
        if (
          typeof token === "string" &&
          token.length <= 16377 &&
          /^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/.test(token)
        ) {
          const payload = JSON.parse(
            Buffer.from(token.split(".")[1], "base64url").toString("utf8"),
          );
          if (payload.aud === audience) return token;
        }
      } catch {}
      throw new Error("PGArbor identity unavailable or wrong audience");
    }, federated);
  }
  constructor(token = env.PGARBOR_SQL_TOKEN, mode) {
    if (mode === federated) {
      this.#token = token;
      return;
    }
    if (typeof token !== "string" || !/^pgas_[0-9a-f]{64}$/.test(token))
      throw new Error("Missing or invalid PGArbor SQL token");
    this.#token = () => token;
  }

  query(sql, options) {
    return this.#execute(sql, options, undefined, false);
  }

  connection() {
    return this.#request();
  }

  queryAt(sql, revision, options) {
    return this.#pinned(sql, options, revision, false);
  }

  save(sql, revision, options) {
    return this.#pinned(sql, options, revision, true);
  }

  #pinned(sql, options, revision, save) {
    if (!Number.isSafeInteger(revision) || revision < 1)
      throw new TypeError("Expected a positive project revision");
    return this.#execute(sql, options, revision, save);
  }

  async #execute(sql, { branch = "main", params } = {}, revision, save) {
    if (
      params !== undefined &&
      (!Array.isArray(params) ||
        Array.from(params).some((v) => v !== null && typeof v !== "string"))
    )
      throw new TypeError("Expected text or null parameters");
    const body = JSON.stringify({
      sql,
      branch,
      params,
      save,
      revision,
    });
    return this.#request(body);
  }

  async #request(body) {
    const token = await this.#token();
    const endpoint = "https://pgarbor.vercel.app/api/free/sql";
    const response = await fetch(body ? endpoint : endpoint + "/connection", {
      method: body ? "POST" : "GET",
      headers: {
        authorization: "Bearer " + token,
        ...(body ? { "content-type": "application/json" } : {}),
      },
      body,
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
