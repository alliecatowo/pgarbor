// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0

export class LockTimeoutError extends Error {
  readonly code: 'LOCK_TIMEOUT';
  readonly sqlstate: '55P03';
  readonly lockName: string;
  readonly timeoutMs: number;
  constructor(lockName: string, timeoutMs: number, message?: string);
}

export interface DbChangeMessage {
  type: 'db-changed';
  fileName: string;
  tabId: string;
  version: number;
  timestamp: number;
  reason: string;
}

export type LockTimeoutHandler<R = unknown> = (
  err: LockTimeoutError,
  ctx: { mode: 'exclusive' | 'shared'; operation: string },
) => R | Promise<R>;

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
  onLockTimeout?: LockTimeoutHandler<unknown> | null;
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
  move?(newName: string): Promise<void>;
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
    options?: { operation?: string; timeoutMs?: number; onTimeout?: null },
  ): Promise<T>;
  withLock<T, R = unknown>(
    mode: 'exclusive' | 'shared',
    fn: () => Promise<T> | T,
    options: { operation?: string; timeoutMs?: number; onTimeout: LockTimeoutHandler<R> },
  ): Promise<T | R>;
  withLock<T, R = unknown>(
    mode: 'exclusive' | 'shared',
    fn: () => Promise<T> | T,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: LockTimeoutHandler<R> | null },
  ): Promise<T | R>;
  withExclusiveLock<T>(
    fn: () => Promise<T> | T,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: null },
  ): Promise<T>;
  withExclusiveLock<T, R = unknown>(
    fn: () => Promise<T> | T,
    options: { operation?: string; timeoutMs?: number; onTimeout: LockTimeoutHandler<R> },
  ): Promise<T | R>;
  withExclusiveLock<T, R = unknown>(
    fn: () => Promise<T> | T,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: LockTimeoutHandler<R> | null },
  ): Promise<T | R>;
  withSharedLock<T>(
    fn: () => Promise<T> | T,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: null },
  ): Promise<T>;
  withSharedLock<T, R = unknown>(
    fn: () => Promise<T> | T,
    options: { operation?: string; timeoutMs?: number; onTimeout: LockTimeoutHandler<R> },
  ): Promise<T | R>;
  withSharedLock<T, R = unknown>(
    fn: () => Promise<T> | T,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: LockTimeoutHandler<R> | null },
  ): Promise<T | R>;
  readBytes(): Promise<Uint8Array | null>;
  writeBytes(bytes: Uint8Array | ArrayBuffer | ArrayBufferView, reason?: string): Promise<{ version: number; persistent: boolean; bytesWritten: number }>;
  transact<T>(
    updater: (current: Uint8Array | null) => Promise<{ bytes?: Uint8Array | null; result?: T; reason?: string } | void | undefined> | { bytes?: Uint8Array | null; result?: T; reason?: string } | void | undefined,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: null },
  ): Promise<{ result: T | undefined; version: number; persistent: boolean }>;
  transact<T, R = unknown>(
    updater: (current: Uint8Array | null) => Promise<{ bytes?: Uint8Array | null; result?: T; reason?: string } | void | undefined> | { bytes?: Uint8Array | null; result?: T; reason?: string } | void | undefined,
    options: { operation?: string; timeoutMs?: number; onTimeout: LockTimeoutHandler<R> },
  ): Promise<{ result: T | undefined; version: number; persistent: boolean } | R>;
  transact<T, R = unknown>(
    updater: (current: Uint8Array | null) => Promise<{ bytes?: Uint8Array | null; result?: T; reason?: string } | void | undefined> | { bytes?: Uint8Array | null; result?: T; reason?: string } | void | undefined,
    options?: { operation?: string; timeoutMs?: number; onTimeout?: LockTimeoutHandler<R> | null },
  ): Promise<{ result: T | undefined; version: number; persistent: boolean } | R>;
  deleteFile(): Promise<{ version: number; persistent: boolean }>;
  status(): { fileName: string; lockName: string; channelName: string; tabId: string; version: number; stale: boolean; persistent: boolean };
  close(): void;
}

export function createOpfsCoordinator(options?: OpfsCoordinatorOptions): OpfsCoordinator;
export function attachWorkerHandler(coordinator: OpfsCoordinator, target: WorkerPortLike): () => void;
