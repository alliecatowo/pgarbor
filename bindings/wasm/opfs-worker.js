// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
/**
 * Multi-tab OPFS + WebLocks (`navigator.locks`) + `BroadcastChannel` coordinator
 * for serializing concurrent access to a single `.pga` file from browsers,
 * DedicatedWorkers, and SharedWorkers.
 *
 * Safari note: `FileSystemFileHandle.createWritable()` is unavailable in Window
 * contexts, so writes use `createSyncAccessHandle()` inside a Worker context.
 * When OPFS throws `SecurityError` or `NotAllowedError` (e.g. private browsing),
 * the coordinator falls back cleanly to volatile in-memory storage instead of
 * failing initial load.
 */

const DEFAULT_FILE_NAME = 'pgarbor.pga';
const DEFAULT_LOCK_TIMEOUT_MS = 5000;

let tabSeq = 0;
function makeTabId() {
  tabSeq += 1;
  const rand = Math.random().toString(36).slice(2, 10);
  return `tab-${tabSeq}-${rand}`;
}

function isStorageAccessDenied(err) {
  if (!err || typeof err !== 'object') return false;
  const name = err.name || '';
  return name === 'SecurityError' || name === 'NotAllowedError';
}

function toBytes(bytes) {
  if (bytes instanceof Uint8Array) return bytes;
  if (bytes instanceof ArrayBuffer) return new Uint8Array(bytes);
  if (ArrayBuffer.isView(bytes)) {
    return new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  }
  throw new TypeError('bytes must be a Uint8Array, ArrayBuffer, or TypedArray');
}

function cloneBytes(bytes) {
  const src = toBytes(bytes);
  const copy = new Uint8Array(src.byteLength);
  copy.set(src);
  return copy;
}

/**
 * Error raised when acquiring the WebLock exceeds `lockTimeoutMs`.
 * Uses PostgreSQL `lock_not_available` SQLSTATE (`55P03`).
 */
export class LockTimeoutError extends Error {
  /**
   * @param {string} lockName
   * @param {number} timeoutMs
   * @param {string} [message]
   */
  constructor(lockName, timeoutMs, message) {
    super(message || `Timed out acquiring lock "${lockName}" after ${timeoutMs}ms`);
    this.name = 'LockTimeoutError';
    this.code = 'LOCK_TIMEOUT';
    this.sqlstate = '55P03';
    this.lockName = lockName;
    this.timeoutMs = timeoutMs;
  }
}

/**
 * Coordinates serialized reads/writes to a single OPFS `.pga` file across tabs.
 */
export class OpfsCoordinator {
  /**
   * @param {object} [options]
   * @param {string} [options.fileName]
   * @param {string} [options.lockName]
   * @param {string} [options.channelName]
   * @param {number} [options.lockTimeoutMs]
   * @param {string} [options.tabId]
   * @param {object | null} [options.locks] - Override `navigator.locks`.
   * @param {object | null} [options.storage] - Override `navigator.storage`.
   * @param {Function | null} [options.BroadcastChannel] - Override `globalThis.BroadcastChannel`.
   * @param {(msg: object) => void} [options.onChange]
   * @param {(err: LockTimeoutError, ctx: { mode: string, operation: string }) => unknown} [options.onLockTimeout]
   * @param {() => number} [options.now]
   */
  constructor(options = {}) {
    this.fileName = options.fileName || DEFAULT_FILE_NAME;
    this.lockName = options.lockName || `pgarbor-opfs:${this.fileName}`;
    this.channelName = options.channelName || `pgarbor-opfs-events:${this.fileName}`;
    this.lockTimeoutMs = typeof options.lockTimeoutMs === 'number'
      ? options.lockTimeoutMs
      : DEFAULT_LOCK_TIMEOUT_MS;
    this.tabId = options.tabId || makeTabId();
    this._now = typeof options.now === 'function' ? options.now : () => Date.now();

    const nav = typeof globalThis.navigator === 'object' ? globalThis.navigator : null;
    this._locks = options.locks !== undefined ? options.locks : (nav && nav.locks ? nav.locks : null);
    this._storage = options.storage !== undefined ? options.storage : (nav && nav.storage ? nav.storage : null);
    const BC = options.BroadcastChannel !== undefined
      ? options.BroadcastChannel
      : (typeof globalThis.BroadcastChannel === 'function' ? globalThis.BroadcastChannel : null);

    this._onLockTimeout = typeof options.onLockTimeout === 'function' ? options.onLockTimeout : null;
    this._listeners = new Set();
    if (typeof options.onChange === 'function') {
      this._listeners.add(options.onChange);
    }

    this.version = 0;
    this.stale = false;
    this.persistent = Boolean(this._storage && typeof this._storage.getDirectory === 'function');
    this._memoryBytes = null;
    this._lockHeld = false;
    this._closed = false;

    this._channel = BC ? new BC(this.channelName) : null;
    if (this._channel) {
      this._channel.onmessage = (event) => this._handleBroadcast(event && event.data);
    }
  }

  _handleBroadcast(msg) {
    if (!msg || typeof msg !== 'object') return;
    if (msg.type !== 'db-changed' || msg.fileName !== this.fileName) return;
    if (msg.tabId === this.tabId) return;
    if (!Number.isSafeInteger(msg.version) || msg.version < 0) return;
    this.version = Math.max(this.version, msg.version);
    this.stale = true;
    for (const listener of [...this._listeners]) {
      try {
        listener(msg);
      } catch {
        // Isolate throwing listeners so other subscribers still receive events.
      }
    }
  }

  _broadcastChange(reason) {
    this.version += 1;
    this.stale = false;
    const msg = {
      type: 'db-changed',
      fileName: this.fileName,
      tabId: this.tabId,
      version: this.version,
      timestamp: this._now(),
      reason,
    };
    if (this._channel) {
      this._channel.postMessage(msg);
    }
    return msg;
  }

  /**
   * Subscribe to change broadcasts originating from other tabs.
   * @param {(msg: object) => void} listener
   * @returns {() => void} Unsubscribe function.
   */
  onChange(listener) {
    if (typeof listener !== 'function') {
      throw new TypeError('listener must be a function');
    }
    this._listeners.add(listener);
    return () => {
      this._listeners.delete(listener);
    };
  }

  /**
   * Run `fn` while holding the WebLock (`exclusive` or `shared`) with timeout failover.
   */
  async withLock(mode, fn, options = {}) {
    if (this._closed) {
      throw new Error('OpfsCoordinator is closed');
    }
    if (this._lockHeld) {
      throw new Error(`Re-entrant lock acquisition on "${this.lockName}" is not allowed`);
    }
    const operation = options.operation || mode;
    const timeoutMs = typeof options.timeoutMs === 'number' ? options.timeoutMs : this.lockTimeoutMs;
    const onTimeout = typeof options.onTimeout === 'function' ? options.onTimeout : this._onLockTimeout;

    if (!this._locks || typeof this._locks.request !== 'function') {
      this._lockHeld = true;
      try {
        return await fn();
      } finally {
        this._lockHeld = false;
      }
    }

    const controller = typeof AbortController === 'function' ? new AbortController() : null;
    let timedOut = false;
    let acquired = false;
    let timer = null;
    let rejectTimeout = null;
    let lockPromise = null;

    try {
      const timeoutPromise = timeoutMs >= 0 && Number.isFinite(timeoutMs)
        ? new Promise((_, reject) => {
            rejectTimeout = reject;
            timer = setTimeout(() => {
              timedOut = true;
              const err = new LockTimeoutError(this.lockName, timeoutMs);
              if (controller) {
                try {
                  controller.abort(err);
                } catch {
                  controller.abort();
                }
              }
              reject(err);
            }, timeoutMs);
            if (timer && typeof timer.unref === 'function') timer.unref();
          })
        : null;

      lockPromise = this._locks.request(
        this.lockName,
        controller ? { mode, signal: controller.signal } : { mode },
        async () => {
          if (timer !== null) {
            clearTimeout(timer);
            timer = null;
          }
          if (timedOut) {
            throw new LockTimeoutError(this.lockName, timeoutMs);
          }
          acquired = true;
          this._lockHeld = true;
          try {
            return await fn();
          } finally {
            this._lockHeld = false;
          }
        },
      );

      return timeoutPromise ? await Promise.race([lockPromise, timeoutPromise]) : await lockPromise;
    } catch (err) {
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
      const isAcquisitionTimeout = !acquired && (
        err instanceof LockTimeoutError || (timedOut && err && err.name === 'AbortError')
      );
      if (isAcquisitionTimeout) {
        const timeoutErr = err instanceof LockTimeoutError
          ? err
          : new LockTimeoutError(this.lockName, timeoutMs);
        if (onTimeout) {
          return await onTimeout(timeoutErr, { mode, operation });
        }
        throw timeoutErr;
      }
      throw err;
    } finally {
      if (timer !== null) {
        clearTimeout(timer);
      }
      // Prevent unhandled rejection if lockPromise rejects after timeoutPromise already won.
      if (rejectTimeout && lockPromise && typeof lockPromise.catch === 'function') {
        lockPromise.catch(() => {});
      }
    }
  }

  /** Run `fn` under an exclusive WebLock. */
  withExclusiveLock(fn, options = {}) {
    return this.withLock('exclusive', fn, options);
  }

  /** Run `fn` under a shared WebLock. */
  withSharedLock(fn, options = {}) {
    return this.withLock('shared', fn, options);
  }

  async _getDirectory() {
    if (!this.persistent || !this._storage) return null;
    try {
      return await this._storage.getDirectory();
    } catch (err) {
      if (isStorageAccessDenied(err)) {
        this.persistent = false;
        return null;
      }
      throw err;
    }
  }

  async _readUnlocked() {
    const dir = await this._getDirectory();
    if (!dir) {
      return this._memoryBytes ? cloneBytes(this._memoryBytes) : null;
    }
    let fileHandle;
    try {
      fileHandle = await dir.getFileHandle(this.fileName, { create: false });
    } catch (err) {
      if (err && err.name === 'NotFoundError') return null;
      if (isStorageAccessDenied(err)) {
        this.persistent = false;
        return this._memoryBytes ? cloneBytes(this._memoryBytes) : null;
      }
      throw err;
    }

    if (typeof fileHandle.createSyncAccessHandle !== 'function') {
      this.persistent = false;
      return this._memoryBytes ? cloneBytes(this._memoryBytes) : null;
    }

    let syncHandle;
    try {
      syncHandle = await fileHandle.createSyncAccessHandle();
      const size = syncHandle.getSize();
      if (size === 0) return new Uint8Array(0);
      const buf = new Uint8Array(size);
      let offset = 0;
      while (offset < size) {
        const view = offset === 0 ? buf : buf.subarray(offset);
        const read = syncHandle.read(view, { at: offset });
        if (typeof read !== 'number' || !Number.isFinite(read) || read <= 0 || read > view.byteLength) {
          throw new Error(
            `Short read from OPFS file "${this.fileName}": unexpected EOF at offset ${offset} of ${size}`,
          );
        }
        offset += read;
      }
      return buf;
    } catch (err) {
      if (isStorageAccessDenied(err)) {
        this.persistent = false;
        return this._memoryBytes ? cloneBytes(this._memoryBytes) : null;
      }
      throw err;
    } finally {
      if (syncHandle && typeof syncHandle.close === 'function') {
        syncHandle.close();
      }
    }
  }

  _writeAllSync(syncHandle, data, label) {
    let offset = 0;
    while (offset < data.byteLength) {
      const view = offset === 0 ? data : data.subarray(offset);
      const written = syncHandle.write(view, { at: offset });
      if (typeof written !== 'number' || !Number.isFinite(written) || written <= 0 || written > view.byteLength) {
        throw new Error(
          `Short write to OPFS file "${label}": wrote ${offset} of ${data.byteLength} bytes`,
        );
      }
      offset += written;
    }
    return offset;
  }

  _writeMemoryFallback(data) {
    this._memoryBytes = cloneBytes(data);
    this.stale = false;
    return { version: this.version, persistent: false, bytesWritten: data.byteLength };
  }

  async _writeUnlocked(bytes, reason) {
    const data = toBytes(bytes);
    const dir = await this._getDirectory();
    if (!dir) {
      return this._writeMemoryFallback(data);
    }

    const tmpName = `${this.fileName}.tmp`;
    let tmpHandle;
    try {
      tmpHandle = await dir.getFileHandle(tmpName, { create: true });
    } catch (err) {
      if (isStorageAccessDenied(err)) {
        this.persistent = false;
        return this._writeMemoryFallback(data);
      }
      throw err;
    }

    if (typeof tmpHandle.createSyncAccessHandle !== 'function') {
      try {
        await dir.removeEntry(tmpName);
      } catch {
        // Ignore cleanup failure when falling back to volatile memory.
      }
      this.persistent = false;
      return this._writeMemoryFallback(data);
    }

    let written = 0;
    if (typeof tmpHandle.move === 'function') {
      let tmpSyncHandle = null;
      let tmpClosed = false;
      let moved = false;
      try {
        tmpSyncHandle = await tmpHandle.createSyncAccessHandle();
        written = this._writeAllSync(tmpSyncHandle, data, tmpName);
        tmpSyncHandle.truncate(data.byteLength);
        tmpSyncHandle.flush();
        tmpSyncHandle.close();
        tmpClosed = true;
        await tmpHandle.move(this.fileName);
        moved = true;
      } catch (err) {
        if (tmpSyncHandle && !tmpClosed && typeof tmpSyncHandle.close === 'function') {
          tmpSyncHandle.close();
          tmpClosed = true;
        }
        if (!moved) {
          try {
            await dir.removeEntry(tmpName);
          } catch {
            // Preserve original error on temp cleanup failure.
          }
        }
        if (isStorageAccessDenied(err)) {
          this.persistent = false;
          return this._writeMemoryFallback(data);
        }
        throw err;
      } finally {
        if (tmpSyncHandle && !tmpClosed && typeof tmpSyncHandle.close === 'function') {
          tmpSyncHandle.close();
        }
      }
    } else {
      try {
        await dir.removeEntry(tmpName);
      } catch {
        // Ignore cleanup failure when atomic rename is unavailable.
      }

      let fileHandle;
      try {
        fileHandle = await dir.getFileHandle(this.fileName, { create: true });
      } catch (err) {
        if (isStorageAccessDenied(err)) {
          this.persistent = false;
          return this._writeMemoryFallback(data);
        }
        throw err;
      }

      if (typeof fileHandle.createSyncAccessHandle !== 'function') {
        this.persistent = false;
        return this._writeMemoryFallback(data);
      }

      let syncHandle;
      try {
        syncHandle = await fileHandle.createSyncAccessHandle();
        written = this._writeAllSync(syncHandle, data, this.fileName);
        syncHandle.truncate(data.byteLength);
        syncHandle.flush();
      } catch (err) {
        if (isStorageAccessDenied(err)) {
          this.persistent = false;
          return this._writeMemoryFallback(data);
        }
        throw err;
      } finally {
        if (syncHandle && typeof syncHandle.close === 'function') {
          syncHandle.close();
        }
      }
    }

    const msg = this._broadcastChange(reason);
    return { version: msg.version, persistent: true, bytesWritten: written };
  }

  /**
   * Read the persisted `.pga` bytes under a shared WebLock.
   * @returns {Promise<Uint8Array | null>}
   */
  readBytes() {
    return this.withSharedLock(
      async () => {
        const bytes = await this._readUnlocked();
        this.stale = false;
        return bytes;
      },
      { operation: 'read' },
    );
  }

  /**
   * Overwrite the persisted `.pga` bytes under an exclusive WebLock and broadcast change.
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @param {string} [reason]
   */
  async writeBytes(bytes, reason = 'write') {
    const data = toBytes(bytes);
    return await this.withExclusiveLock(
      () => this._writeUnlocked(data, reason),
      { operation: 'write' },
    );
  }

  /**
   * Atomically read -> transform -> write under a single exclusive WebLock.
   */
  async transact(updater, options = {}) {
    if (typeof updater !== 'function') {
      throw new TypeError('updater must be a function');
    }
    return await this.withExclusiveLock(
      async () => {
        const current = await this._readUnlocked();
        const outcome = await updater(current);
        if (outcome && outcome.bytes !== undefined && outcome.bytes !== null) {
          const writeInfo = await this._writeUnlocked(outcome.bytes, outcome.reason || 'write');
          return {
            result: outcome.result,
            version: writeInfo.version,
            persistent: writeInfo.persistent,
          };
        }
        return {
          result: outcome ? outcome.result : undefined,
          version: this.version,
          persistent: this.persistent,
        };
      },
      { operation: 'transact', ...options },
    );
  }

  /**
   * Remove the `.pga` file from OPFS (or clear the in-memory fallback) and broadcast change.
   */
  deleteFile() {
    return this.withExclusiveLock(
      async () => {
        const dir = await this._getDirectory();
        if (!dir) {
          this._memoryBytes = null;
          this.stale = false;
          return { version: this.version, persistent: false };
        }
        try {
          await dir.removeEntry(this.fileName);
        } catch (err) {
          if (err && err.name !== 'NotFoundError') {
            if (isStorageAccessDenied(err)) {
              this.persistent = false;
              this._memoryBytes = null;
              this.stale = false;
              return { version: this.version, persistent: false };
            }
            throw err;
          }
        }
        const msg = this._broadcastChange('delete');
        return { version: msg.version, persistent: this.persistent };
      },
      { operation: 'delete' },
    );
  }

  /** Return a snapshot of coordinator state. */
  status() {
    return {
      fileName: this.fileName,
      lockName: this.lockName,
      channelName: this.channelName,
      tabId: this.tabId,
      version: this.version,
      stale: this.stale,
      persistent: this.persistent,
    };
  }

  /** Release the BroadcastChannel and listeners. */
  close() {
    if (this._closed) return;
    this._closed = true;
    this._listeners.clear();
    if (this._channel) {
      this._channel.onmessage = null;
      this._channel.close();
      this._channel = null;
    }
  }
}

/** Convenience factory for `OpfsCoordinator`. */
export function createOpfsCoordinator(options = {}) {
  return new OpfsCoordinator(options);
}

/**
 * Attach an RPC message handler to a DedicatedWorker (`self`) or SharedWorker `MessagePort`.
 * Supported `req.op` values: `'read'`, `'write'`, `'delete'`, `'status'`.
 *
 * @returns {() => void} Detach function.
 */
export function attachWorkerHandler(coordinator, target) {
  if (!coordinator || !target || typeof target.postMessage !== 'function') {
    throw new TypeError('attachWorkerHandler requires a coordinator and MessagePort/Worker target');
  }
  const onMessage = async (event) => {
    const req = event && event.data;
    if (!req || typeof req !== 'object' || req.id === undefined) return;
    try {
      let result;
      switch (req.op) {
        case 'read':
          result = await coordinator.readBytes();
          break;
        case 'write':
          result = await coordinator.writeBytes(req.bytes, req.reason || 'write');
          break;
        case 'delete':
          result = await coordinator.deleteFile();
          break;
        case 'status':
          result = coordinator.status();
          break;
        default:
          throw new Error(`Unsupported OPFS worker op: ${String(req.op)}`);
      }
      target.postMessage({ id: req.id, ok: true, result });
    } catch (err) {
      target.postMessage({
        id: req.id,
        ok: false,
        error: {
          name: err && err.name ? err.name : 'Error',
          code: err && err.code ? err.code : null,
          sqlstate: err && err.sqlstate ? err.sqlstate : 'XX000',
          message: err instanceof Error ? err.message : String(err),
        },
      });
    }
  };
  target.onmessage = onMessage;
  if (typeof target.start === 'function') {
    target.start();
  }
  return () => {
    if (target.onmessage === onMessage) {
      target.onmessage = null;
    }
  };
}
