'use strict';
// Node binding for PGArbor over the C ABI (include/pgarbor.h) using koffi.
// Handles are bound to the creating thread by the engine: use from the main thread only
// (do not use from worker_threads other than the one that opened the database).
const path = require('node:path');
const fs = require('node:fs');

const OPEN_CREATE = 1, OPEN_READONLY = 2, OPEN_MEMORY = 4;
const TRANSACTION_STATUS_IDLE = 'idle';
const TRANSACTION_STATUS_INTRANS = 'intrans';
const TRANSACTION_STATUS_INERROR = 'inerror';
const TXN_STATUS_MAP = {
  73: TRANSACTION_STATUS_IDLE,    // 'I'
  84: TRANSACTION_STATUS_INTRANS, // 'T'
  69: TRANSACTION_STATUS_INERROR, // 'E'
};
const BRANCH_OPT_RE = /(?:^|\s)-c(?:\s+|)pgarbor\.branch=\S+/g;
let ephemeralSeq = 0;

function findLib() {
  if (process.env.PGARBOR_LIB) return process.env.PGARBOR_LIB;
  const name = process.platform === 'darwin' ? 'libpgarbor_ffi.dylib'
    : process.platform === 'win32' ? 'pgarbor_ffi.dll' : 'libpgarbor_ffi.so';
  const packaged = path.join(__dirname, name);
  if (fs.existsSync(packaged)) return packaged;
  let dir = __dirname;
  for (let i = 0; i < 6; i++, dir = path.dirname(dir)) {
    for (const profile of ['release', 'debug']) {
      const cand = path.join(dir, 'target', profile, name);
      if (fs.existsSync(cand)) return cand;
    }
  }
  return name;
}

class PgarborError extends Error {
  constructor(sqlstate, message, detail = null, hint = null) {
    super(`${sqlstate}: ${message}`);
    this.name = 'PgarborError';
    this.sqlstate = sqlstate;
    this.detail = detail;
    this.hint = hint;
  }
}

let koffiMod;
function getKoffi() {
  if (!koffiMod) koffiMod = require('koffi');
  return koffiMod;
}

let lib;
function load() {
  if (lib) return lib;
  const koffi = getKoffi();
  const l = koffi.load(findLib());
  lib = {
    errcode: l.func('const char *pga_errcode()'),
    errmsg: l.func('const char *pga_errmsg()'),
    errdetail: l.func('const char *pga_errdetail()'),
    errhint: l.func('const char *pga_errhint()'),
    version: l.func('const char *pga_version()'),
    open: l.func('int pga_open(const char *path, uint32_t flags, _Out_ uint64_t *out)'),
    close: l.func('int pga_close(uint64_t db)'),
    sessionOpen: l.func('int pga_session_open(uint64_t db, const char *branch, const char *user, const char *dbname, _Out_ uint64_t *out)'),
    sessionClose: l.func('int pga_session_close(uint64_t s)'),
    execJson: l.func('void *pga_exec_json(uint64_t s, const char *sql)'),
    execParamsJson: l.func('void *pga_exec_params_json(uint64_t s, const char *sql, uint32_t nparams, const char **params)'),
    stringFree: l.func('void pga_string_free(void *p)'),
    txnStatus: l.func('int pga_txn_status(uint64_t s)'),
    cancel: l.func('int pga_cancel(uint64_t s)'),
    branchCreate: l.func('int pga_branch_create(uint64_t db, const char *name, const char *from)'),
    branchDelete: l.func('int pga_branch_delete(uint64_t db, const char *name)'),
    branchList: l.func('const char *pga_branch_list(uint64_t db)'),
    branchDirectoryJson: l.func('void *pga_branch_directory_json(uint64_t db)'),
    snapshotCreate: l.func('int pga_snapshot_create(uint64_t db, const char *branch, const char *label)'),
    branchFromSnapshot: l.func('int pga_branch_from_snapshot(uint64_t db, const char *name, const char *branch, const char *label)'),
    branchDiffJson: l.func('void *pga_branch_diff_json(uint64_t db, const char *name, const char *against)'),
    branchReset: l.func('int pga_branch_reset(uint64_t db, const char *name, const char *to_branch)'),
    branchUndo: l.func('int pga_branch_undo(uint64_t db, const char *name, const char *to, const char *undo_backup)'),
    compact: l.func('int pga_compact(uint64_t db)'),
  };
  return lib;
}

function lastError() {
  const l = load();
  return new PgarborError(l.errcode() || 'XX000', l.errmsg() || 'unknown error', l.errdetail() || null, l.errhint() || null);
}

function decodeOwnedJson(ptr) {
  const l = load();
  if (!ptr) throw lastError();
  try {
    return JSON.parse(getKoffi().decode(ptr, 'char', -1));
  } finally {
    l.stringFree(ptr);
  }
}

function formatExecResult(doc) {
  const last = doc.length ? doc[doc.length - 1] : { columns: [], rows: [], tag: '' };
  const m = /(\d+)$/.exec(last.tag);
  return {
    columns: last.columns.map((c) => c.name),
    rows: last.rows,
    tag: last.tag,
    rowCount: m ? Number(m[1]) : -1,
    all: doc,
  };
}

function encodeParam(value) {
  if (value === null || value === undefined) return null;
  if (typeof value === 'boolean') return value ? 'true' : 'false';
  if (Buffer.isBuffer(value)) return `\\x${value.toString('hex')}`;
  if (value instanceof Uint8Array || ArrayBuffer.isView(value)) {
    const buf = Buffer.from(value.buffer, value.byteOffset, value.byteLength);
    return `\\x${buf.toString('hex')}`;
  }
  return String(value);
}

function nextEphemeralName(prefix = 'ephemeral') {
  ephemeralSeq += 1;
  return `${prefix}-${process.pid}-${ephemeralSeq}`;
}

/**
 * Rewrite a PostgreSQL connection URL to target a PGArbor branch using Wave 30 wire routing.
 * Defaults to `database%40branch` in the path component; `{ mode: 'options' }` uses
 * `?options=-c%20pgarbor.branch%3DNAME` with `=` percent-encoded for strict libpq parsing.
 */
function branchUrl(baseUrl, branch, { mode = 'dbname' } = {}) {
  if (!baseUrl || typeof baseUrl !== 'string') {
    throw new TypeError('baseUrl must be a non-empty string');
  }
  if (!branch || typeof branch !== 'string') {
    throw new TypeError('branch must be a non-empty string');
  }
  if (mode !== 'dbname' && mode !== 'options') {
    throw new TypeError(`unsupported branchUrl mode: ${mode}`);
  }
  const hashIdx = baseUrl.indexOf('#');
  const hash = hashIdx >= 0 ? baseUrl.slice(hashIdx) : '';
  const withoutHash = hashIdx >= 0 ? baseUrl.slice(0, hashIdx) : baseUrl;
  const queryIdx = withoutHash.indexOf('?');
  const query = queryIdx >= 0 ? withoutHash.slice(queryIdx + 1) : '';
  const withoutQuery = queryIdx >= 0 ? withoutHash.slice(0, queryIdx) : withoutHash;
  const schemeIdx = withoutQuery.indexOf('://');
  if (schemeIdx < 0) {
    throw new TypeError(`invalid PostgreSQL URL: ${baseUrl}`);
  }
  const slashIdx = withoutQuery.indexOf('/', schemeIdx + 3);
  const authority = slashIdx >= 0 ? withoutQuery.slice(0, slashIdx) : withoutQuery;
  const rawDb = slashIdx >= 0 ? withoutQuery.slice(slashIdx + 1) : '';
  const decodedDb = rawDb ? decodeURIComponent(rawDb) : 'postgres';
  const at = decodedDb.lastIndexOf('@');
  const baseDb = (at >= 0 ? decodedDb.slice(0, at) : decodedDb) || 'postgres';
  const encodedBranch = encodeURIComponent(branch);
  if (mode === 'options') {
    const otherParams = [];
    const optionParts = [];
    if (query) {
      for (const part of query.split('&')) {
        if (!part) continue;
        if (part.startsWith('options=')) {
          const decodedOpt = decodeURIComponent(part.slice('options='.length)).trim();
          const cleaned = decodedOpt.replace(BRANCH_OPT_RE, '').trim();
          if (cleaned) optionParts.push(cleaned);
        } else {
          otherParams.push(part);
        }
      }
    }
    optionParts.push(`-c pgarbor.branch=${branch}`);
    otherParams.push(`options=${encodeURIComponent(optionParts.join(' '))}`);
    return `${authority}/${encodeURIComponent(baseDb)}?${otherParams.join('&')}${hash}`;
  }
  const qs = query ? `?${query}` : '';
  return `${authority}/${encodeURIComponent(baseDb)}%40${encodedBranch}${qs}${hash}`;
}

class Connection {
  constructor(db, session, { ownsDb = true, branch = 'main' } = {}) {
    this._db = db;
    this._session = session;
    this._ownsDb = ownsDb;
    this.branch = branch;
  }

  /** Execute SQL; returns {columns, rows, tag, rowCount} of the last statement and `all` of every statement. */
  exec(sql) {
    const l = load();
    if (!this._session) throw new PgarborError('08003', 'connection is closed');
    return formatExecResult(decodeOwnedJson(l.execJson(this._session, sql)));
  }

  /** Execute a single parameterized statement using text-format bound parameters. */
  execParams(sql, params = []) {
    const l = load();
    if (!this._session) throw new PgarborError('08003', 'connection is closed');
    const encoded = params.map(encodeParam);
    const ptr = l.execParamsJson(this._session, sql, encoded.length, encoded.length ? encoded : null);
    return formatExecResult(decodeOwnedJson(ptr));
  }

  /** Return the ReadyForQuery transaction status ('idle', 'intrans', or 'inerror'). */
  transactionStatus() {
    if (!this._session) throw new PgarborError('08003', 'connection is closed');
    const code = load().txnStatus(this._session);
    if (code === 0) throw lastError();
    const status = TXN_STATUS_MAP[code];
    if (!status) throw new PgarborError('XX000', `unexpected transaction status code ${code} from pga_txn_status`);
    return status;
  }

  /** Request cancellation of the active query on this session. */
  cancel() {
    if (!this._session) throw new PgarborError('08003', 'connection is closed');
    if (load().cancel(this._session) !== 0) throw lastError();
  }

  createBranch(name, from = 'main') {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    if (load().branchCreate(this._db, name, from) !== 0) throw lastError();
  }

  deleteBranch(name) {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    if (load().branchDelete(this._db, name) !== 0) throw lastError();
  }

  branches() {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    const out = load().branchList(this._db);
    if (out === null) throw lastError();
    return out.split('\n').filter(Boolean);
  }

  branchDirectory() {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    return decodeOwnedJson(load().branchDirectoryJson(this._db));
  }

  diffBranch(name, against = null) {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    return decodeOwnedJson(load().branchDiffJson(this._db, name, against ?? null));
  }

  resetBranch(name, target) {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    if (load().branchReset(this._db, name, target) !== 0) throw lastError();
  }

  undoBranch(name, { to = null, undoBackup = null } = {}) {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    if (load().branchUndo(this._db, name, to ?? null, undoBackup ?? null) !== 0) throw lastError();
  }

  createSnapshot(branch, label) {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    if (load().snapshotCreate(this._db, branch, label) !== 0) throw lastError();
  }

  createBranchFromSnapshot(name, branch, label) {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    if (load().branchFromSnapshot(this._db, name, branch, label) !== 0) throw lastError();
  }

  compact() {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    if (load().compact(this._db) !== 0) throw lastError();
  }

  _openBranchSession(branch) {
    const l = load();
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    const sess = [0n];
    if (l.sessionOpen(this._db, branch, null, null, sess) !== 0) throw lastError();
    return new Connection(this._db, sess[0], { ownsDb: false, branch });
  }

  /**
   * Create a scratch copy-on-write branch, invoke `fn(branchConn)`, and always clean up the
   * branch (both synchronous throws and rejected promises) unless `keep: true`.
   */
  withEphemeralBranch(fn, { from = 'main', prefix = 'ephemeral', keep = false } = {}) {
    if (!this._db) throw new PgarborError('08003', 'connection is closed');
    const name = nextEphemeralName(prefix);
    this.createBranch(name, from);
    let child;
    try {
      child = this._openBranchSession(name);
    } catch (err) {
      if (!keep) {
        try { this.deleteBranch(name); } catch (_) { /* best-effort cleanup */ }
      }
      throw err;
    }
    const cleanup = () => {
      try { child.close(); } catch (_) { /* best-effort cleanup */ }
      if (!keep) {
        try { this.deleteBranch(name); } catch (_) { /* best-effort cleanup */ }
      }
    };
    let result;
    try {
      result = fn(child);
    } catch (err) {
      cleanup();
      throw err;
    }
    if (result && typeof result.then === 'function') {
      return result.then(
        (value) => { cleanup(); return value; },
        (err) => { cleanup(); throw err; },
      );
    }
    cleanup();
    return result;
  }

  close() {
    const l = load();
    if (this._session) {
      l.sessionClose(this._session);
      this._session = 0n;
    }
    if (this._ownsDb && this._db) {
      const rc = l.close(this._db);
      this._db = 0n;
      if (rc !== 0) throw lastError();
    } else if (!this._ownsDb) {
      this._db = 0n;
    }
  }
}

function connect(file, { create = true, readOnly = false, memory = false, branch = 'main' } = {}) {
  const l = load();
  const flags = (create ? OPEN_CREATE : 0) | (readOnly ? OPEN_READONLY : 0) | (memory ? OPEN_MEMORY : 0);
  const db = [0n];
  if (l.open(file, flags, db) !== 0) throw lastError();
  const sess = [0n];
  if (l.sessionOpen(db[0], branch, null, null, sess) !== 0) {
    const err = lastError();
    l.close(db[0]);
    throw err;
  }
  return new Connection(db[0], sess[0], { ownsDb: true, branch });
}

module.exports = {
  connect,
  branchUrl,
  encodeParam,
  PgarborError,
  TRANSACTION_STATUS_IDLE,
  TRANSACTION_STATUS_INTRANS,
  TRANSACTION_STATUS_INERROR,
  version: () => load().version(),
};
