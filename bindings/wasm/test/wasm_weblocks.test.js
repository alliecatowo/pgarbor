// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  LockTimeoutError,
  OpfsCoordinator,
  PgarborWasmError,
  attachWorkerHandler,
  createOpfsCoordinator,
  open,
} from '../index.js';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PKG_ROOT = path.resolve(__dirname, '..');
const REPO_VERSION_PATH = path.resolve(PKG_ROOT, '..', '..', 'packaging', 'VERSION');

function createMockWasmModule() {
  let activeBranch = 'main';
  let branches = new Set(['main']);
  let initialized = false;
  let storedBytes = new Uint8Array([1, 2, 3, 4]);
  const calls = [];

  return {
    calls,
    version: () => '0.1.0-pre-alpha.5',
    transaction_status: () => 'I',
    current_branch: () => activeBranch,
    exec: (sql) => {
      calls.push({ fn: 'exec', sql });
      initialized = true;
      if (sql === 'BOOM') {
        return JSON.stringify({
          ok: false,
          error: { sqlstate: '42601', message: 'syntax error', detail: 'bad token', hint: 'check SQL' },
        });
      }
      return JSON.stringify({
        ok: true,
        results: [{ columns: [{ name: 'v', type_oid: 23 }], rows: [['42']], tag: 'SELECT 1' }],
      });
    },
    exec_params: (sql, params) => {
      calls.push({ fn: 'exec_params', sql, params });
      initialized = true;
      return JSON.stringify({
        ok: true,
        results: [{ columns: [{ name: 'p', type_oid: 25 }], rows: [[params[0]]], tag: 'SELECT 1' }],
      });
    },
    fork_branch: (name, from) => {
      calls.push({ fn: 'fork_branch', name, from });
      if (!branches.has(from)) {
        return JSON.stringify({ ok: false, error: { sqlstate: '3D000', message: 'missing branch', detail: null, hint: null } });
      }
      branches.add(name);
      return JSON.stringify({ ok: true });
    },
    switch_branch: (name) => {
      calls.push({ fn: 'switch_branch', name });
      activeBranch = name;
      return JSON.stringify({ ok: true });
    },
    delete_branch: (name) => {
      calls.push({ fn: 'delete_branch', name });
      if (name === activeBranch) {
        return JSON.stringify({ ok: false, error: { sqlstate: '55006', message: 'active branch', detail: null, hint: null } });
      }
      branches.delete(name);
      return JSON.stringify({ ok: true });
    },
    branch_directory: () => JSON.stringify({ branches: [...branches] }),
    branch_diff: (branch, against) => JSON.stringify({ ok: true, diff: { branch, against: against ?? null } }),
    branch_reset: () => JSON.stringify({ ok: true }),
    branch_undo: () => JSON.stringify({ ok: true, backup: 'bak_1' }),
    create_snapshot: () => JSON.stringify({ ok: true }),
    fork_snapshot: () => JSON.stringify({ ok: true }),
    compact: () => {
      calls.push({ fn: 'compact' });
      return JSON.stringify({ ok: true });
    },
    save_image: () => {
      calls.push({ fn: 'save_image' });
      return storedBytes.slice();
    },
    open_image: (bytes) => {
      calls.push({ fn: 'open_image', length: bytes.byteLength });
      if (initialized) {
        throw new Error('Open a database in a fresh instance');
      }
      initialized = true;
      storedBytes = new Uint8Array(bytes);
      branches = new Set(['main', 'dev']);
      activeBranch = 'main';
      return ['main', 'dev'];
    },
  };
}

function createMockWebLocks() {
  const queues = new Map();
  const active = new Map();
  const trace = [];

  function stateFor(name) {
    if (!queues.has(name)) queues.set(name, []);
    if (!active.has(name)) active.set(name, { exclusive: 0, shared: 0 });
    return { queue: queues.get(name), act: active.get(name) };
  }

  function pump(name) {
    const { queue, act } = stateFor(name);
    while (queue.length > 0) {
      const next = queue[0];
      if (next.aborted) {
        queue.shift();
        continue;
      }
      if (next.mode === 'exclusive') {
        if (act.exclusive > 0 || act.shared > 0) break;
        queue.shift();
        act.exclusive += 1;
        runEntry(name, next);
      } else {
        if (act.exclusive > 0) break;
        queue.shift();
        act.shared += 1;
        runEntry(name, next);
      }
    }
  }

  function runEntry(name, entry) {
    const { act } = stateFor(name);
    trace.push({ event: 'acquire', name, mode: entry.mode });
    Promise.resolve()
      .then(() => entry.cb({ name, mode: entry.mode }))
      .then(entry.resolve, entry.reject)
      .finally(() => {
        if (entry.mode === 'exclusive') act.exclusive -= 1;
        else act.shared -= 1;
        trace.push({ event: 'release', name, mode: entry.mode });
        pump(name);
      });
  }

  return {
    trace,
    request(name, options, cb) {
      const mode = (options && options.mode) || 'exclusive';
      const signal = options && options.signal;
      return new Promise((resolve, reject) => {
        if (signal && signal.aborted) {
          const err = new Error('The request is aborted.');
          err.name = 'AbortError';
          reject(err);
          return;
        }
        const entry = { mode, cb, resolve, reject, aborted: false };
        if (signal) {
          signal.addEventListener('abort', () => {
            entry.aborted = true;
            const err = new Error('The request is aborted.');
            err.name = 'AbortError';
            reject(err);
            pump(name);
          }, { once: true });
        }
        stateFor(name).queue.push(entry);
        pump(name);
      });
    },
  };
}

function createMockBroadcastChannelClass() {
  const rooms = new Map();
  return class MockBroadcastChannel {
    constructor(name) {
      this.name = name;
      this.onmessage = null;
      this.closed = false;
      if (!rooms.has(name)) rooms.set(name, new Set());
      rooms.get(name).add(this);
    }
    postMessage(data) {
      const peers = rooms.get(this.name);
      if (!peers) return;
      for (const peer of peers) {
        if (!peer.closed && typeof peer.onmessage === 'function') {
          peer.onmessage({ data });
        }
      }
    }
    close() {
      this.closed = true;
      const peers = rooms.get(this.name);
      if (peers) peers.delete(this);
    }
  };
}

function createMockOpfsStorage(options = {}) {
  const files = new Map();
  const handleLog = [];
  let failOnWrite = options.failOnWrite || null;
  let failOnRead = options.failOnRead || null;
  let failOnDirectory = options.failOnDirectory || null;

  const storage = {
    files,
    handleLog,
    setFailOnWrite(err) { failOnWrite = err; },
    setFailOnRead(err) { failOnRead = err; },
    setFailOnDirectory(err) { failOnDirectory = err; },
    async getDirectory() {
      if (failOnDirectory) throw failOnDirectory;
      return {
        async getFileHandle(name, opts) {
          if (!files.has(name)) {
            if (opts && opts.create) {
              files.set(name, new Uint8Array(0));
            } else {
              const err = new Error(`File not found: ${name}`);
              err.name = 'NotFoundError';
              throw err;
            }
          }
          return {
            async createSyncAccessHandle() {
              const entry = { closed: false, ops: [] };
              handleLog.push(entry);
              return {
                getSize() {
                  entry.ops.push('getSize');
                  return (files.get(name) || new Uint8Array(0)).byteLength;
                },
                read(buffer, optsRead) {
                  entry.ops.push('read');
                  if (failOnRead) throw failOnRead;
                  const src = files.get(name) || new Uint8Array(0);
                  const at = (optsRead && optsRead.at) || 0;
                  const slice = src.subarray(at, at + buffer.byteLength);
                  buffer.set(slice);
                  return slice.byteLength;
                },
                truncate(size) {
                  entry.ops.push(`truncate:${size}`);
                  const cur = files.get(name) || new Uint8Array(0);
                  const next = new Uint8Array(size);
                  next.set(cur.subarray(0, Math.min(cur.byteLength, size)));
                  files.set(name, next);
                },
                write(buffer, optsWrite) {
                  entry.ops.push('write');
                  if (failOnWrite) throw failOnWrite;
                  const at = (optsWrite && optsWrite.at) || 0;
                  const cur = files.get(name) || new Uint8Array(0);
                  const end = Math.max(cur.byteLength, at + buffer.byteLength);
                  const next = new Uint8Array(end);
                  next.set(cur);
                  next.set(buffer, at);
                  files.set(name, next);
                  return buffer.byteLength;
                },
                flush() {
                  entry.ops.push('flush');
                },
                close() {
                  entry.closed = true;
                  entry.ops.push('close');
                },
              };
            },
          };
        },
        async removeEntry(name) {
          if (!files.has(name)) {
            const err = new Error(`File not found: ${name}`);
            err.name = 'NotFoundError';
            throw err;
          }
          files.delete(name);
        },
      };
    },
  };
  return storage;
}

describe('package metadata', () => {
  it('syncs version with packaging/VERSION and has zero runtime dependencies', () => {
    const pkg = JSON.parse(fs.readFileSync(path.join(PKG_ROOT, 'package.json'), 'utf8'));
    const repoVersion = fs.readFileSync(REPO_VERSION_PATH, 'utf8').trim();
    assert.equal(pkg.name, '@alliecatowo/pgarbor-wasm');
    assert.equal(pkg.version, repoVersion);
    assert.equal(pkg.license, 'PolyForm-Small-Business-1.0.0');
    assert.equal(pkg.dependencies, undefined);
    assert.ok(fs.existsSync(path.join(PKG_ROOT, 'index.d.ts')));
    assert.ok(fs.existsSync(path.join(PKG_ROOT, 'opfs-worker.js')));
    assert.ok(fs.existsSync(path.join(PKG_ROOT, 'README.md')));
  });
});

describe('PgarborWasm wrapper', () => {
  it('supports open, exec, query, branches, compact, exportBytes, and importBytes', async () => {
    const mod1 = createMockWasmModule();
    const db = await open({ module: mod1, createModule: () => createMockWasmModule() });

    assert.equal(db.version(), '0.1.0-pre-alpha.5');
    assert.equal(db.transactionStatus(), 'I');
    assert.equal(db.currentBranch(), 'main');

    const res = db.exec('SELECT 42');
    assert.deepEqual(res.columns, ['v']);
    assert.deepEqual(res.rows, [['42']]);
    assert.equal(res.rowCount, 1);

    const q = db.query('SELECT $1', [null]);
    assert.deepEqual(q.rows, [[null]]);
    const q2 = db.query('SELECT $1', [new Uint8Array([0xde, 0xad])]);
    assert.deepEqual(q2.rows, [['\\xdead']]);

    assert.throws(() => db.exec('BOOM'), (err) => {
      assert.ok(err instanceof PgarborWasmError);
      assert.equal(err.sqlstate, '42601');
      assert.equal(err.detail, 'bad token');
      assert.equal(err.hint, 'check SQL');
      return true;
    });

    assert.deepEqual(db.createBranch('feat'), { ok: true, branch: 'feat', from: 'main' });
    db.switchBranch('feat');
    assert.equal(db.currentBranch(), 'feat');
    assert.throws(() => db.deleteBranch('feat'), (err) => err.sqlstate === '55006');
    db.switchBranch('main');
    db.deleteBranch('feat');
    db.compact();

    const bytes = db.exportBytes();
    assert.deepEqual([...bytes], [1, 2, 3, 4]);

    const imported = await db.importBytes(new Uint8Array([9, 8, 7]));
    assert.deepEqual(imported, ['main', 'dev']);
    assert.deepEqual([...db.exportBytes()], [9, 8, 7]);
    db.close();
  });

  it('rejects re-importing bytes into an initialized module without createModule', async () => {
    const db = await open({ module: createMockWasmModule() });
    db.exec('SELECT 1');
    await assert.rejects(
      () => db.importBytes(new Uint8Array([1, 2])),
      (err) => err instanceof PgarborWasmError && err.sqlstate === '55006',
    );
    db.close();
  });
});

describe('OpfsCoordinator multi-tab WebLocks + BroadcastChannel + OPFS', () => {
  it('serializes concurrent multi-tab writes and broadcasts changes without self-echo', async () => {
    const locks = createMockWebLocks();
    const BC = createMockBroadcastChannelClass();
    const storage = createMockOpfsStorage();

    const tabAEvents = [];
    const tabBEvents = [];
    const tabA = createOpfsCoordinator({
      fileName: 'shared.pga',
      tabId: 'tab-A',
      locks,
      storage,
      BroadcastChannel: BC,
      onChange: (msg) => tabAEvents.push(msg),
    });
    const tabB = createOpfsCoordinator({
      fileName: 'shared.pga',
      tabId: 'tab-B',
      locks,
      storage,
      BroadcastChannel: BC,
      onChange: (msg) => tabBEvents.push(msg),
    });

    await tabA.writeBytes(new Uint8Array([0]), 'init');

    let inFlight = 0;
    let maxInFlight = 0;
    const bump = (coord, delta) => coord.transact(async (current) => {
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      await new Promise((r) => setTimeout(r, 10));
      const nextVal = (current ? current[0] : 0) + delta;
      inFlight -= 1;
      return { bytes: new Uint8Array([nextVal]), result: nextVal, reason: `bump+${delta}` };
    });

    const [r1, r2, r3] = await Promise.all([bump(tabA, 1), bump(tabB, 10), bump(tabA, 100)]);
    assert.equal(maxInFlight, 1, 'exclusive locks must serialize concurrent writers');
    assert.deepEqual([r1.result, r2.result, r3.result].sort((a, b) => a - b), [1, 11, 111]);

    const finalBytes = await tabB.readBytes();
    assert.deepEqual([...finalBytes], [111]);

    // Tab A emitted 3 writes (init, +1, +100); Tab B emitted 1 (+10). No self-echo.
    assert.equal(tabBEvents.length, 3);
    assert.ok(tabBEvents.every((e) => e.tabId === 'tab-A' && e.type === 'db-changed'));
    assert.equal(tabAEvents.length, 1);
    assert.equal(tabAEvents[0].tabId, 'tab-B');

    // Every SyncAccessHandle was cleanly closed.
    assert.ok(storage.handleLog.length > 0);
    assert.ok(storage.handleLog.every((h) => h.closed));

    tabA.close();
    tabB.close();
  });

  it('closes SyncAccessHandle and releases lock on write/read errors', async () => {
    const locks = createMockWebLocks();
    const BC = createMockBroadcastChannelClass();
    const storage = createMockOpfsStorage();
    const coord = new OpfsCoordinator({
      fileName: 'err.pga',
      locks,
      storage,
      BroadcastChannel: BC,
    });

    storage.setFailOnWrite(new Error('disk full'));
    await assert.rejects(() => coord.writeBytes(new Uint8Array([1, 2, 3])), /disk full/);
    assert.equal(storage.handleLog.at(-1).closed, true);

    // Lock must be released so the next write succeeds cleanly.
    storage.setFailOnWrite(null);
    await coord.writeBytes(new Uint8Array([4, 5, 6]), 'retry');
    assert.equal(storage.handleLog.at(-1).closed, true);
    assert.deepEqual([...(await coord.readBytes())], [4, 5, 6]);

    storage.setFailOnRead(new Error('read io error'));
    await assert.rejects(() => coord.readBytes(), /read io error/);
    assert.equal(storage.handleLog.at(-1).closed, true);
    coord.close();
  });

  it('supports lock-timeout failover when another tab holds an exclusive lock', async () => {
    const locks = createMockWebLocks();
    const BC = createMockBroadcastChannelClass();
    const storage = createMockOpfsStorage();
    let releaseBlocker;
    const blockerHeld = new Promise((resolve) => {
      locks.request('pgarbor-opfs:busy.pga', { mode: 'exclusive' }, () => new Promise((r) => {
        releaseBlocker = r;
        resolve();
      }));
    });
    await blockerHeld;

    let failoverSeen = null;
    const coord = createOpfsCoordinator({
      fileName: 'busy.pga',
      locks,
      storage,
      BroadcastChannel: BC,
      lockTimeoutMs: 25,
    });

    await assert.rejects(
      () => coord.writeBytes(new Uint8Array([7])),
      (err) => err instanceof LockTimeoutError && err.sqlstate === '55P03',
    );

    const fallbackResult = await coord.withExclusiveLock(
      () => 'should-not-run',
      {
        timeoutMs: 25,
        onTimeout: (err, ctx) => {
          failoverSeen = { sqlstate: err.sqlstate, mode: ctx.mode };
          return 'volatile-fallback';
        },
      },
    );
    assert.equal(fallbackResult, 'volatile-fallback');
    assert.deepEqual(failoverSeen, { sqlstate: '55P03', mode: 'exclusive' });

    releaseBlocker();
    // Wait a tick for blocker lock release and verify coordinator works again.
    await coord.writeBytes(new Uint8Array([42]), 'after-release');
    assert.deepEqual([...(await coord.readBytes())], [42]);
    coord.close();
  });

  it('falls back to volatile in-memory storage on SecurityError / NotAllowedError', async () => {
    const locks = createMockWebLocks();
    const BC = createMockBroadcastChannelClass();
    const secErr = new Error('private mode');
    secErr.name = 'SecurityError';
    const storage = createMockOpfsStorage({ failOnDirectory: secErr });

    const coord = createOpfsCoordinator({
      fileName: 'private.pga',
      locks,
      storage,
      BroadcastChannel: BC,
    });

    const w = await coord.writeBytes(new Uint8Array([10, 20, 30]), 'mem');
    assert.equal(w.persistent, false);
    assert.equal(coord.persistent, false);
    assert.deepEqual([...(await coord.readBytes())], [10, 20, 30]);
    await coord.deleteFile();
    assert.equal(await coord.readBytes(), null);
    coord.close();
  });

  it('handles SharedWorker/DedicatedWorker RPC messages via attachWorkerHandler', async () => {
    const locks = createMockWebLocks();
    const BC = createMockBroadcastChannelClass();
    const storage = createMockOpfsStorage();
    const coord = createOpfsCoordinator({
      fileName: 'worker.pga',
      locks,
      storage,
      BroadcastChannel: BC,
    });

    const replies = [];
    const port = {
      onmessage: null,
      started: false,
      start() { this.started = true; },
      postMessage(msg) { replies.push(msg); },
    };

    const detach = attachWorkerHandler(coord, port);
    assert.equal(port.started, true);

    await port.onmessage({ data: { id: 1, op: 'write', bytes: new Uint8Array([5, 6]) } });
    await port.onmessage({ data: { id: 2, op: 'read' } });
    await port.onmessage({ data: { id: 3, op: 'status' } });
    await port.onmessage({ data: { id: 4, op: 'delete' } });
    await port.onmessage({ data: { id: 5, op: 'bogus' } });

    assert.equal(replies[0].ok, true);
    assert.deepEqual([...replies[1].result], [5, 6]);
    assert.equal(replies[2].result.fileName, 'worker.pga');
    assert.equal(replies[3].ok, true);
    assert.equal(replies[4].ok, false);

    detach();
    assert.equal(port.onmessage, null);
    coord.close();
  });
});
