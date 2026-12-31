// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export interface Options {
  branch?: string;
  params?: readonly (string | null)[];
}
export interface Connection {
  id: string;
  target: "project" | "preview";
  branch: string | null;
  writable: boolean;
  revision: number;
  expires: number;
}
export interface Reply {
  revision: number;
  remaining: number;
  results: {
    columns: { name: string; type_oid: number }[];
    rows: (string | null)[][];
    tag: string;
    total: number;
  }[];
}
export class CloudError extends Error {
  constructor(status: number);
  readonly status: number;
}
export class Client {
  constructor(token?: string);
  static vercel(
    audience: string,
    provider: (options: { audience: string }) => Promise<string> | string,
  ): Client;
  connection(): Promise<Connection>;
  queryAt(sql: string, revision: number, options?: Options): Promise<Reply>;
  query(sql: string, options?: Options): Promise<Reply>;
  save(sql: string, revision: number, options?: Options): Promise<Reply>;
}
