// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
/**
 * Zero-dependency JS wrapper around the `pgarbor-wasm` wasm-bindgen module.
 *
 * Works in browsers (Main thread, DedicatedWorker, SharedWorker) and Node.js.
 */

export {
  LockTimeoutError,
  OpfsCoordinator,
  attachWorkerHandler,
  createOpfsCoordinator,
} from './opfs-worker.js';

/**
 * Error raised when `pgarbor-wasm` returns `{ ok: false, error: { ... } }`.
 */
export class PgarborWasmError extends Error {
  /**
   * @param {string} sqlstate
   * @param {string} message
   * @param {string | null} [detail]
   * @param {string | null} [hint]
   */
  constructor(sqlstate, message, detail = null, hint = null) {
    super(`${sqlstate}: ${message}`);
    this.name = 'PgarborWasmError';
    this.sqlstate = sqlstate;
    this.detail = detail;
    this.hint = hint;
  }
}

function parseEnvelope(raw) {
  const doc = typeof raw === 'string' ? JSON.parse(raw) : raw;
  if (!doc || typeof doc !== 'object') {
    throw new PgarborWasmError('XX000', 'Invalid JSON envelope returned by pgarbor-wasm');
  }
  if (!doc.ok) {
    const err = doc.error || {};
    throw new PgarborWasmError(
      err.sqlstate || 'XX000',
      err.message || 'Unknown PGArbor WASM error',
      err.detail ?? null,
      err.hint ?? null,
    );
  }
  return doc;
}

function parseRowCount(tag) {
  if (typeof tag !== 'string') return -1;
  const match = /(\d+)$/.exec(tag);
  return match ? Number(match[1]) : -1;
}

function formatResults(results) {
  const list = Array.isArray(results) ? results : [];
  const last = list.length ? list[list.length - 1] : { columns: [], rows: [], tag: '' };
  const rawCols = Array.isArray(last.columns) ? last.columns : [];
  return {
    columns: rawCols.map((c) => c.name),
    columnTypes: rawCols,
    rows: Array.isArray(last.rows) ? last.rows : [],
    tag: typeof last.tag === 'string' ? last.tag : '',
    rowCount: parseRowCount(last.tag),
    all: list,
  };
}

function normalizeParam(value) {
  if (value === null || value === undefined) return null;
  if (typeof value === 'boolean') return value ? 'true' : 'false';
  if (value instanceof Uint8Array) {
    let hex = '\\x';
    for (let i = 0; i < value.length; i += 1) {
      hex += value[i].toString(16).padStart(2, '0');
    }
    return hex;
  }
  if (ArrayBuffer.isView(value)) {
    return normalizeParam(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
  }
  if (value instanceof Date) return value.toISOString();
  if (typeof value === 'object') return JSON.stringify(value);
  return String(value);
}

function toUint8Array(bytes) {
  if (bytes instanceof Uint8Array) return bytes;
  if (bytes instanceof ArrayBuffer) return new Uint8Array(bytes);
  if (ArrayBuffer.isView(bytes)) {
    return new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  }
  throw new TypeError('bytes must be a Uint8Array, ArrayBuffer, or TypedArray');
}

function assertModule(mod) {
  if (!mod || typeof mod.exec !== 'function') {
    throw new TypeError('Expected a pgarbor-wasm module exposing exec()');
  }
  return mod;
}

/**
 * High-level wrapper around a single `pgarbor-wasm` module instance.
 */
export class PgarborWasm {
  /**
   * @param {object} mod - Instantiated `pgarbor-wasm` bindings module.
   * @param {object} [options]
   * @param {() => Promise<object> | object} [options.createModule] - Optional factory used by `importBytes()` to replace the single-init WASM module.
   * @param {import('./opfs-worker.js').OpfsCoordinator | null} [options.coordinator] - Optional multi-tab OPFS/WebLocks coordinator.
   * @param {boolean} [options.ownsCoordinator] - When false, `close()` leaves `coordinator` open for other handles sharing it (defaults to true when `coordinator` is provided).
   */
  constructor(mod, options = {}) {
    this._mod = assertModule(mod);
    this._createModule = typeof options.createModule === 'function' ? options.createModule : null;
    this._coordinator = options.coordinator || null;
    this._ownsCoordinator = options.ownsCoordinator !== undefined
      ? Boolean(options.ownsCoordinator)
      : Boolean(this._coordinator);
    this._hasInitialized = Boolean(options.initialized);
    this._closed = false;
  }

  _assertOpen() {
    if (this._closed) {
      throw new PgarborWasmError('08003', 'Database handle is closed');
    }
  }

  /** @returns {string} */
  version() {
    this._assertOpen();
    return this._mod.version();
  }

  /** @returns {'I' | 'T' | 'E' | '?'} */
  transactionStatus() {
    this._assertOpen();
    return this._mod.transaction_status();
  }

  /** @returns {string} */
  currentBranch() {
    this._assertOpen();
    return this._mod.current_branch();
  }

  /**
   * Execute one or more SQL statements (simple query protocol).
   * @param {string} sql
   */
  exec(sql) {
    this._assertOpen();
    if (typeof sql !== 'string') {
      throw new TypeError('sql must be a string');
    }
    this._hasInitialized = true;
    const doc = parseEnvelope(this._mod.exec(sql));
    return formatResults(doc.results);
  }

  /**
   * Execute a query with optional positional parameters (`$1`, `$2`, ...).
   * @param {string} sql
   * @param {Array<unknown>} [params]
   */
  query(sql, params) {
    this._assertOpen();
    if (typeof sql !== 'string') {
      throw new TypeError('sql must be a string');
    }
    if (params === undefined || params === null) {
      return this.exec(sql);
    }
    if (!Array.isArray(params)) {
      throw new TypeError('params must be an array when provided');
    }
    if (typeof this._mod.exec_params !== 'function') {
      throw new PgarborWasmError('0A000', 'Module does not expose exec_params()');
    }
    this._hasInitialized = true;
    const bound = params.map(normalizeParam);
    const doc = parseEnvelope(this._mod.exec_params(sql, bound));
    return formatResults(doc.results);
  }

  /**
   * Create a branch from `from` (defaults to the active branch).
   * @param {string} name
   * @param {string} [from]
   */
  createBranch(name, from) {
    this._assertOpen();
    const base = from === undefined ? this.currentBranch() : from;
    this._hasInitialized = true;
    parseEnvelope(this._mod.fork_branch(name, base));
    return { ok: true, branch: name, from: base };
  }

  /**
   * Delete a non-active branch while no transaction is open.
   * @param {string} name
   */
  deleteBranch(name) {
    this._assertOpen();
    this._hasInitialized = true;
    parseEnvelope(this._mod.delete_branch(name));
    return { ok: true, branch: name };
  }

  /**
   * Switch the active session to another branch.
   * @param {string} name
   */
  switchBranch(name) {
    this._assertOpen();
    this._hasInitialized = true;
    parseEnvelope(this._mod.switch_branch(name));
    return { ok: true, branch: name };
  }

  /**
   * Return the parsed branch/snapshot directory.
   */
  branchDirectory() {
    this._assertOpen();
    this._hasInitialized = true;
    try {
      return JSON.parse(this._mod.branch_directory());
    } catch (err) {
      if (err instanceof PgarborWasmError) throw err;
      throw new PgarborWasmError('XX000', err instanceof Error ? err.message : String(err));
    }
  }

  /**
   * Compute schema diff for `branch` against `against` (or its fork point).
   * @param {string} branch
   * @param {string | null} [against]
   */
  branchDiff(branch, against = null) {
    this._assertOpen();
    this._hasInitialized = true;
    const doc = parseEnvelope(this._mod.branch_diff(branch, against ?? undefined));
    return doc.diff;
  }

  /**
   * Reset `branch` to the head of `toBranch`.
   * @param {string} branch
   * @param {string} toBranch
   */
  branchReset(branch, toBranch) {
    this._assertOpen();
    this._hasInitialized = true;
    parseEnvelope(this._mod.branch_reset(branch, toBranch));
    return { ok: true };
  }

  /**
   * Undo `branch` to a prior timestamp/LSN, snapshot label, or branch name.
   * @param {string} branch
   * @param {string | null} [to]
   * @param {string | null} [undoBackup]
   */
  branchUndo(branch, to = null, undoBackup = null) {
    this._assertOpen();
    this._hasInitialized = true;
    const doc = parseEnvelope(
      this._mod.branch_undo(branch, to ?? undefined, undoBackup ?? undefined),
    );
    return { ok: true, backup: doc.backup };
  }

  /**
   * Pin the committed root of `branch` under `label`.
   * @param {string} branch
   * @param {string} label
   */
  createSnapshot(branch, label) {
    this._assertOpen();
    this._hasInitialized = true;
    parseEnvelope(this._mod.create_snapshot(branch, label));
    return { ok: true };
  }

  /**
   * Fork a new branch `name` from snapshot `label` on `branch`.
   * @param {string} name
   * @param {string} branch
   * @param {string} label
   */
  forkSnapshot(name, branch, label) {
    this._assertOpen();
    this._hasInitialized = true;
    parseEnvelope(this._mod.fork_snapshot(name, branch, label));
    return { ok: true };
  }

  /**
   * Compact the in-memory `.pga` container.
   */
  compact() {
    this._assertOpen();
    this._hasInitialized = true;
    parseEnvelope(this._mod.compact());
    return { ok: true };
  }

  /**
   * Export the complete database image (all branches) as bytes.
   * @returns {Uint8Array}
   */
  exportBytes() {
    this._assertOpen();
    this._hasInitialized = true;
    try {
      const out = this._mod.save_image();
      return out instanceof Uint8Array ? out : new Uint8Array(out);
    } catch (err) {
      if (err instanceof PgarborWasmError) throw err;
      throw new PgarborWasmError('XX000', err instanceof Error ? err.message : String(err));
    }
  }

  /**
   * Import a complete `.pga` image. If this instance has already initialized
   * a database, `createModule` (passed to `open()` or `options.createModule`)
   * is required because `pgarbor-wasm` only allows `open_image()` in a fresh
   * module instance.
   *
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @param {object} [options]
   * @param {() => Promise<object> | object} [options.createModule]
   * @returns {Promise<string[]>} Live branch names in the loaded image.
   */
  async importBytes(bytes, options = {}) {
    this._assertOpen();
    const data = toUint8Array(bytes);
    const factory = typeof options.createModule === 'function'
      ? options.createModule
      : this._createModule;

    let target = this._mod;
    let swapped = false;
    if (this._hasInitialized) {
      if (!factory) {
        throw new PgarborWasmError(
          '55006',
          'Open a database in a fresh instance or supply createModule to re-import bytes',
        );
      }
      target = assertModule(await factory());
      swapped = true;
    }

    try {
      const branches = target.open_image(data);
      if (swapped) this._mod = target;
      this._hasInitialized = true;
      return Array.isArray(branches) ? branches : [];
    } catch (err) {
      if (err instanceof PgarborWasmError) throw err;
      throw new PgarborWasmError('XX000', err instanceof Error ? err.message : String(err));
    }
  }

  /**
   * Close this wrapper and release any owned OPFS coordinator channel.
   */
  close() {
    if (this._closed) return;
    this._closed = true;
    if (this._ownsCoordinator && this._coordinator && typeof this._coordinator.close === 'function') {
      this._coordinator.close();
    }
  }
}

/**
 * Open a PGArbor WASM database instance.
 *
 * @param {object} [options]
 * @param {object} [options.module] - Already-instantiated `pgarbor-wasm` module.
 * @param {() => Promise<object> | object} [options.createModule] - Factory producing a fresh `pgarbor-wasm` module.
 * @param {Uint8Array | ArrayBuffer | ArrayBufferView} [options.bytes] - Optional `.pga` image to load on open.
 * @param {import('./opfs-worker.js').OpfsCoordinator | null} [options.coordinator] - Optional OPFS/WebLocks coordinator.
 * @param {boolean} [options.ownsCoordinator] - When false, `close()` leaves `coordinator` open for reuse.
 * @returns {Promise<PgarborWasm>}
 */
export async function open(options = {}) {
  let mod = options.module || null;
  const createModule = typeof options.createModule === 'function' ? options.createModule : null;

  if (!mod && createModule) {
    mod = await createModule();
  }
  if (!mod) {
    throw new TypeError('open() requires options.module or options.createModule');
  }

  const coordinator = options.coordinator || null;
  const ownsCoordinator = options.ownsCoordinator !== undefined
    ? Boolean(options.ownsCoordinator)
    : Boolean(coordinator);

  try {
    const db = new PgarborWasm(mod, {
      createModule,
      coordinator,
      ownsCoordinator: options.ownsCoordinator,
      initialized: false,
    });

    if (options.bytes !== undefined && options.bytes !== null) {
      await db.importBytes(options.bytes);
    }
    return db;
  } catch (err) {
    if (ownsCoordinator && coordinator && typeof coordinator.close === 'function') {
      try {
        coordinator.close();
      } catch {
        // Preserve original assertModule/importBytes error.
      }
    }
    throw err;
  }
}
