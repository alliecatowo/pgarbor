import type { Connection, ParamValue } from './index'

export interface DrizzleQueryResult {
  columns: string[]
  rows: (string | null)[][]
  rowCount: number
  tag: string
}

export type DrizzleMethod = 'all' | 'get' | 'values' | 'execute'

export interface DrizzleAdapter {
  readonly provider: 'pg'
  readonly adapterName: 'pgarbor-embedded-drizzle'
  query(sql: string, params?: ParamValue[]): Promise<DrizzleQueryResult>
  queryObjects(sql: string, params?: ParamValue[]): Promise<Record<string, string | null>[]>
  execute(sql: string, params?: ParamValue[]): Promise<number>
  batch(queries: { sql: string, params?: ParamValue[] }[]): Promise<DrizzleQueryResult[]>
  transaction<T>(fn: (tx: DrizzleAdapter) => Promise<T>): Promise<T>
  drizzleCallback(
    sql: string,
    params?: ParamValue[],
    method?: DrizzleMethod,
  ): Promise<{ rows: unknown[], rowCount?: number }>
  close(): Promise<void>
}

export interface PrismaQuery {
  sql: string
  args?: ParamValue[]
  argTypes?: unknown[]
}

export interface PrismaResultSet {
  columnNames: string[]
  columnTypes: number[]
  rows: (string | null)[][]
}

export interface PrismaTransaction {
  readonly provider: 'postgres'
  readonly adapterName: 'pgarbor-embedded-prisma'
  readonly options: { usePhantomQuery: boolean }
  queryRaw(query: PrismaQuery): Promise<PrismaResultSet>
  executeRaw(query: PrismaQuery): Promise<number>
  commit(): Promise<void>
  rollback(): Promise<void>
}

export interface PrismaAdapter {
  readonly provider: 'postgres'
  readonly adapterName: 'pgarbor-embedded-prisma'
  queryRaw(query: PrismaQuery): Promise<PrismaResultSet>
  executeRaw(query: PrismaQuery): Promise<number>
  executeScript(script: string): Promise<void>
  startTransaction(isolationLevel?: string): Promise<PrismaTransaction>
  dispose(): Promise<void>
}

export const PRISMA_COLUMN_TYPE: Readonly<Record<number, number>>
export function mapPgOidToPrismaType(oid: number): number
export function createDrizzleAdapter(connection: Connection): DrizzleAdapter
export function createPrismaAdapter(connection: Connection): PrismaAdapter
