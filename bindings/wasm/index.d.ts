// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0

export interface PgarborColumnMeta {
  name: string;
  type_oid: number;
}

export interface PgarborStatementResult {
  columns: PgarborColumnMeta[];
  rows: Array<Array<string | null>>;
  tag: string;
}

export interface PgarborQueryResult {
  columns: string[];
  columnTypes: PgarborColumnMeta[];
  rows: Array<Array<string | null>>;
  tag: string;
  rowCount: number;
  all: PgarborStatementResult[];
}

export type TransactionStatus = 'I' | 'T' | 'E' | '?';

export interface PgarborWasmModule {
  exec(sql: string): string;
  exec_params?(sql: string, params: Array<string | null>): string;
  open_image(bytes: Uint8Array): string[];
  save_image(): Uint8Array;
  branch_directory(): string;
  current_branch(): string;
  branch_diff(branch: string, against?: string): string;
  branch_reset(branch: string, toBranch: string): string;
  branch_undo(branch: string, to?: string, undoBackup?: string): string;
  create_snapshot(branch: string, label: string): string;
  fork_snapshot(name: string, branch: string, label: string): string;
  fork_branch(name: string, from: string): string;
  delete_branch(name: string): string;
  switch_branch(name: string): string;
  compact(): string;
  transaction_status(): TransactionStatus;
  version(): string;
}

export class PgarborWasmError extends Error {
  readonly sqlstate: string;
  readonly detail: string | null;
  readonly hint: string | null;
  constructor(sqlstate: string, message: string, detail?: string | null, hint?: string | null);
}

export class LockTimeoutError extends Error {
  readonly code: 'LOCK_TIMEOUT';
  readonly sqlstate: '55P03';
  readonly lockName: string;
  readonly timeoutMs: number;
  constructor(lockName: string, timeoutMs: number, message?: string);
}

export interface OpenOptions {
  module?: PgarborWasmModule;
  createModule?: () => Promise<PgarborWasmModule> | PgarborWasmModule;
  bytes?: Uint8Array | ArrayBuffer | ArrayBufferView;
  coordinator?: OpfsCoordinator | null;
}

export interface ImportBytesOptions {
  createModule?: () => Promise<PgarborWasmModule> | PgarborWasmModule;
}

export class PgarborWasm {
  constructor(
    mod: PgarborWasmModule,
    options?: {
      createModule?: (() => Promise<PgarborWasmModule> | PgarborWasmModule) | null;
      coordinator?: OpfsCoordinator | null;
      initialized?: boolean;
    },
  );
  version(): string;
  transactionStatus(): TransactionStatus;
  currentBranch(): string;
  exec(sql: string): PgarborQueryResult;
  query(sql: string, params?: unknown[] | null): PgarborQueryResult;
  createBranch(name: string, from?: string): { ok: true; branch: string; from: string };
  deleteBranch(name: string): { ok: true; branch: string };
  switchBranch(name: string): { ok: true; branch: string };
  branchDirectory(): unknown;
  branchDiff(branch: string, against?: string | null): unknown;
  branchReset(branch: string, toBranch: string): { ok: true };
  branchUndo(branch: string, to?: string | null, undoBackup?: string | null): { ok: true; backup: string };
  createSnapshot(branch: string, label: string): { ok: true };
  forkSnapshot(name: string, branch: string, label: string): { ok: true };
  compact(): { ok: true };
  exportBytes(): Uint8Array;
  importBytes(bytes: Uint8Array | ArrayBuffer | ArrayBufferView, options?: ImportBytesOptions): Promise<string[]>;
  close(): void;
}

export function open(options?: OpenOptions): Promise<PgarborWasm>;

export interface DbChangeMessage {
  type: 'db-changed';
  fileName: string;
  tabId: string;
  version: number;
  timestamp: number;
  reason: string;
}

export interface OpfsCoordinatorOptions {
  fileName?: string;
  lockName?: string;
  channelName?: string;
  lockTimeoutMs?: number;
  tabId?: string;
  locks?: LockManagerLike | null;
  storage?: StorageManagerLike | null;
  BroadcastChannel?: BroadcastChannelConstructorLike | null;
  onChange?: ((msg: DbChangeMessage) => void) | null;
  onLockTimeout?: ((err: LockTimeoutError, ctx: { mode: 'exclusive' | 'shared'; operation: string }) => unknown) | null;
  now?: () => number;
}

export interface LockManagerLike {
  request<T>(
    name: string,
    options: { mode?: 'exclusive' | 'shared'; ifAvailable?: boolean; signal?: AbortSignal },
    callback: (lock: unknown) => Promise<T> | T,
  ): Promise<T>;
}

export interface SyncAccessHandleLike {
  getSize(): number;
  read(buffer: Uint8Array, options?: { at?: number }): number;
  write(buffer: Uint8Array, options?: { at?: number }): number;
  truncate(newSize: number): void;
  flush(): void;
  close(): void;
}

export interface FileHandleLike {
  createSyncAccessHandle(): Promise<SyncAccessHandleLike>;
}

export interface DirectoryHandleLike {
  getFileHandle(name: string, options?: { create?: boolean }): Promise<FileHandleLike>;
  removeEntry(name: string): Promise<void>;
}

export interface StorageManagerLike {
  getDirectory(): Promise<DirectoryHandleLike>;
}

export interface BroadcastChannelLike {
  onmessage: ((event: { data: unknown }) => void) | null;
  postMessage(message: unknown): void;
  close(): void;
}

export interface BroadcastChannelConstructorLike {
  new (name: string): BroadcastChannelLike;
}

export interface WorkerPortLike {
  onmessage: ((event: { data: unknown }) => void) | null;
  postMessage(message: unknown): void;
  start?(): void;
}

export class OpfsCoordinator {
  readonly fileName: string;
  readonly lockName: string;
  readonly channelName: string;
  readonly lockTimeoutMs: number;
  readonly tabId: string;
  version: number;
  stale: boolean;
  persistent: boolean;
  constructor(options?: OpfsCoordinatorOptions);
  onChange(listener: (msg: DbChangeMessage) => void): () => void;
  withLock<T>(
    mode: 'exclusive' | 'shared',
    fn: () => Promise<T> | T,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: OpfsCoordinatorOptions['onLockTimeout'] },
  ): Promise<T>;
  withExclusiveLock<T>(
    fn: () => Promise<T> | T,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: OpfsCoordinatorOptions['onLockTimeout'] },
  ): Promise<T>;
  withSharedLock<T>(
    fn: () => Promise<T> | T,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: OpfsCoordinatorOptions['onLockTimeout'] },
  ): Promise<T>;
  readBytes(): Promise<Uint8Array | null>;
  writeBytes(bytes: Uint8Array | ArrayBuffer | ArrayBufferView, reason?: string): Promise<{ version: number; persistent: boolean; bytesWritten: number }>;
  transact<T>(
    updater: (current: Uint8Array | null) => Promise<{ bytes?: Uint8Array | null; result?: T; reason?: string }> | { bytes?: Uint8Array | null; result?: T; reason?: string },
    options?: { timeoutMs?: number; onTimeout?: OpfsCoordinatorOptions['onLockTimeout'] },
  ): Promise<{ result: T | undefined; version: number; persistent: boolean }>;
  deleteFile(): Promise<{ version: number; persistent: boolean }>;
  status(): { fileName: string; lockName: string; channelName: string; tabId: string; version: number; stale: boolean; persistent: boolean };
  close(): void;
}

export function createOpfsCoordinator(options?: OpfsCoordinatorOptions): OpfsCoordinator;
export function attachWorkerHandler(coordinator: OpfsCoordinator, target: WorkerPortLike): () => void;
