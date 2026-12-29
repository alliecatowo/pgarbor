// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0

import type {
  BroadcastChannelConstructorLike,
  BroadcastChannelLike,
  DbChangeMessage,
  DirectoryHandleLike,
  FileHandleLike,
  LockManagerLike,
  OpfsCoordinatorOptions,
  StorageManagerLike,
  SyncAccessHandleLike,
  WorkerPortLike,
} from './opfs-worker.js';
import {
  LockTimeoutError,
  OpfsCoordinator,
  attachWorkerHandler,
  createOpfsCoordinator,
} from './opfs-worker.js';

export {
  LockTimeoutError,
  OpfsCoordinator,
  attachWorkerHandler,
  createOpfsCoordinator,
};
export type {
  BroadcastChannelConstructorLike,
  BroadcastChannelLike,
  DbChangeMessage,
  DirectoryHandleLike,
  FileHandleLike,
  LockManagerLike,
  OpfsCoordinatorOptions,
  StorageManagerLike,
  SyncAccessHandleLike,
  WorkerPortLike,
};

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

export interface OpenOptions {
  module?: PgarborWasmModule;
  createModule?: () => Promise<PgarborWasmModule> | PgarborWasmModule;
  bytes?: Uint8Array | ArrayBuffer | ArrayBufferView;
  coordinator?: OpfsCoordinator | null;
  ownsCoordinator?: boolean;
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
      ownsCoordinator?: boolean;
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
  branchUndo(branch: string, to?: string | null, undoBackup?: string | null): { ok: true; backup?: string };
  createSnapshot(branch: string, label: string): { ok: true };
  forkSnapshot(name: string, branch: string, label: string): { ok: true };
  compact(): { ok: true };
  exportBytes(): Uint8Array;
  importBytes(bytes: Uint8Array | ArrayBuffer | ArrayBufferView, options?: ImportBytesOptions): Promise<string[]>;
  close(): void;
}

export function open(options?: OpenOptions): Promise<PgarborWasm>;
