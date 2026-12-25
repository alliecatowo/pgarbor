export class PgarborError extends Error {
  sqlstate: string
  detail: string | null
  hint: string | null
}
export interface Statement {
  columns: { name: string, type_oid: number }[]
  rows: (string | null)[][]
  tag: string
}
export interface Connection {
  exec(sql: string): {
    columns: string[], rows: Statement['rows'], tag: string, rowCount: number, all: Statement[]
  }
  createBranch(name: string, from?: string): void
  deleteBranch(name: string): void
  branches(): string[]
  close(): void
}
export function connect(file: string, options?: {
  create?: boolean, readOnly?: boolean, memory?: boolean, branch?: string
}): Connection
export function version(): string
