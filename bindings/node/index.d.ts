export class PgarborError extends Error {
  sqlstate: string
  detail: string | null
  hint: string | null
}
export type TransactionStatus = 'idle' | 'intrans' | 'inerror'
export const TRANSACTION_STATUS_IDLE: 'idle'
export const TRANSACTION_STATUS_INTRANS: 'intrans'
export const TRANSACTION_STATUS_INERROR: 'inerror'
export type ParamValue = string | number | bigint | boolean | Buffer | Uint8Array | null | undefined
export interface Statement {
  columns: { name: string, type_oid: number }[]
  rows: (string | null)[][]
  tag: string
}
export interface QueryResult {
  columns: string[]
  rows: Statement['rows']
  tag: string
  rowCount: number
  all: Statement[]
}
export interface BranchDirectorySnapshot {
  label: string
  sequence: string
}
export interface BranchDirectoryEntry {
  name: string
  from: string
  snapshots: BranchDirectorySnapshot[]
}
export interface SchemaChange {
  kind: 'added' | 'removed' | 'modified'
  object_type: string
  name: string
  details: string[]
}
export interface BranchDiff {
  branch: string
  against: string | null
  base_seq: number
  head_seq: number
  rendered: string
  schema: SchemaChange[]
}
export interface UndoBranchOptions {
  to?: string | null
  undoBackup?: string | null
}
export interface EphemeralBranchOptions {
  from?: string
  prefix?: string
  keep?: boolean
}
export interface BranchUrlOptions {
  mode?: 'dbname' | 'options'
}
export interface ConnectOptions {
  create?: boolean
  readOnly?: boolean
  memory?: boolean
  branch?: string
}
export interface Connection {
  readonly branch: string
  exec(sql: string): QueryResult
  execParams(sql: string, params?: ParamValue[]): QueryResult
  transactionStatus(): TransactionStatus
  cancel(): void
  createBranch(name: string, from?: string): void
  deleteBranch(name: string): void
  branches(): string[]
  branchDirectory(): BranchDirectoryEntry[]
  diffBranch(name: string, against?: string | null): BranchDiff
  resetBranch(name: string, target: string): void
  undoBranch(name: string, options?: UndoBranchOptions): void
  createSnapshot(branch: string, label: string): void
  createBranchFromSnapshot(name: string, branch: string, label: string): void
  compact(): void
  withEphemeralBranch<T>(fn: (branchConn: Connection) => T, options?: EphemeralBranchOptions): T
  close(): void
}
export function connect(file: string, options?: ConnectOptions): Connection
export function branchUrl(baseUrl: string, branch: string, options?: BranchUrlOptions): string
export function encodeParam(value: ParamValue): string | null
export function version(): string
