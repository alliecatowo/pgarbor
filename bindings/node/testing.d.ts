import type { Connection, ConnectOptions, EphemeralBranchOptions, ParamValue, QueryResult } from './index'

export interface BranchHarness {
  setup(): Connection
  teardown(): void
  branch(): string
  connection(): Connection
  exec(sql: string): QueryResult
  execParams(sql: string, params?: ParamValue[]): QueryResult
  withBranch<T>(fn: (branchConn: Connection) => T, options?: EphemeralBranchOptions): T
}

export function withBranchTest<T>(
  dbOrPath: Connection | string,
  fn: (branchConn: Connection) => T,
  options?: ConnectOptions & EphemeralBranchOptions,
): T

export function createBranchHarness(
  fileOrConn: Connection | string,
  options?: ConnectOptions & EphemeralBranchOptions,
): BranchHarness
