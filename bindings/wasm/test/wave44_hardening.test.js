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
  createOpfsCoordinator,
  open,
} from '../index.js';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PKG_ROOT = path.resolve(__dirname, '..');

function createMockWasmModule(overrides = {}) {
  return {
    version: () => '0.1.0-pre-alpha.5',
    transaction_status: () => 'I',
    current_branch: () => 'main',
    exec: () => JSON.stringify({ ok: true, results: [] }),
    branch_directory: () => JSON.stringify({ branches: ['main'] }),
    ...overrides,
  };
}

function createMockWebLocks() {
  const queues = new Map();
  const active = new Map();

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
    Promise.resolve()
      .then(() => entry.cb({ name, mode: entry.mode }))
      .then(entry.resolve, entry.reject)
      .finally(() => {
        if (entry.mode === 'exclusive') act.exclusive -= 1;
        else act.shared -= 1;
        pump(name);
      });
  }

  return {
    request(name, options, cb) {
      const mode = (options && options.mode) || 'exclusive';
      const signal = options && options.signal;
      return new Promise((resolve, reject) => {
        if (signal && signal.aborted) {
          const err = new Error('aborted');
          err.name = 'AbortError';
          reject(err);
          return;
        }
        const entry = { mode, cb, resolve, reject, aborted: false };
        if (signal) {
          signal.addEventListener('abort', () => {
            entry.aborted = true;
            const err = new Error('aborted');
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
      this.sent = [];
      if (!rooms.has(name)) rooms.set(name, new Set());
      rooms.get(name).add(this);
    }
    postMessage(data) {
      this.sent.push(data);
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

function createAdvancedMockStorage(opts = {}) {
  const files = new Map();
  const opsLog = [];
  const withMove = Boolean(opts.withMove);
  const maxWriteChunk = opts.maxWriteChunk ?? Infinity;
  const maxReadChunk = opts.maxReadChunk ?? Infinity;
  const failWriteAfterChunks = opts.failWriteAfterChunks ?? Infinity;
  const returnZeroWrite = Boolean(opts.returnZeroWrite);
  const returnZeroReadAfter = opts.returnZeroReadAfter ?? Infinity;
  const omitSyncAccessHandle = Boolean(opts.omitSyncAccessHandle);

  return {
    files,
    opsLog,
    async getDirectory() {
      return {
        async getFileHandle(name, fhOpts) {
          if (!files.has(name)) {
            if (fhOpts && fhOpts.create) {
              files.set(name, new Uint8Array(0));
            } else {
              const err = new Error(`Not found: ${name}`);
              err.name = 'NotFoundError';
              throw err;
            }
          }
          const handle = {};
          if (!omitSyncAccessHandle) {
            handle.createSyncAccessHandle = async () => {
              let writeChunks = 0;
              let readChunks = 0;
              return {
                getSize() {
                  return (files.get(name) || new Uint8Array(0)).byteLength;
                },
                read(buffer, readOpts) {
                  opsLog.push({ op: 'read', name, at: readOpts?.at || 0, len: buffer.byteLength });
                  readChunks += 1;
                  if (readChunks > returnZeroReadAfter) return 0;
                  const src = files.get(name) || new Uint8Array(0);
                  const at = (readOpts && readOpts.at) || 0;
                  const count = Math.min(buffer.byteLength, maxReadChunk, Math.max(0, src.byteLength - at));
                  buffer.set(src.subarray(at, at + count));
                  return count;
                },
                write(buffer, writeOpts) {
                  opsLog.push({ op: 'write', name, at: writeOpts?.at || 0, len: buffer.byteLength });
                  if (returnZeroWrite) return 0;
                  writeChunks += 1;
                  if (writeChunks > failWriteAfterChunks) {
                    throw new Error('simulated write failure');
                  }
                  const at = (writeOpts && writeOpts.at) || 0;
                  const count = Math.min(buffer.byteLength, maxWriteChunk);
                  const cur = files.get(name) || new Uint8Array(0);
                  const end = Math.max(cur.byteLength, at + count);
                  const next = new Uint8Array(end);
                  next.set(cur);
                  next.set(buffer.subarray(0, count), at);
                  files.set(name, next);
                  return count;
                },
                truncate(size) {
                  opsLog.push({ op: 'truncate', name, size });
                  const cur = files.get(name) || new Uint8Array(0);
                  const next = new Uint8Array(size);
                  next.set(cur.subarray(0, Math.min(cur.byteLength, size)));
                  files.set(name, next);
                },
                flush() {
                  opsLog.push({ op: 'flush', name });
                },
                close() {
                  opsLog.push({ op: 'close', name });
                },
              };
            };
          }
          if (withMove) {
            handle.move = async (newName) => {
              opsLog.push({ op: 'move', from: name, to: newName });
              const data = files.get(name);
              files.set(newName, data ? data.slice() : new Uint8Array(0));
              files.delete(name);
            };
          }
          return handle;
        },
        async removeEntry(name) {
          opsLog.push({ op: 'remove', name });
          if (!files.has(name)) {
            const err = new Error(`Not found: ${name}`);
            err.name = 'NotFoundError';
            throw err;
          }
          files.delete(name);
        },
      };
    },
  };
}

describe('Wave 44 OPFS & WASM hardening', () => {
  it('writes atomically via temp-file swap with multi-chunk write loop and preserves original on error', async () => {
    const storage = createAdvancedMockStorage({ withMove: true, maxWriteChunk: 3 });
    storage.files.set('atomic.pga', new Uint8Array([9, 9, 9, 9]));

    const coord = createOpfsCoordinator({
      fileName: 'atomic.pga',
      locks: createMockWebLocks(),
      storage,
      BroadcastChannel: createMockBroadcastChannelClass(),
    });

    await coord.writeBytes(new Uint8Array([1, 2, 3, 4, 5, 6, 7]), 'atomic-ok');
    assert.deepEqual([...storage.files.get('atomic.pga')], [1, 2, 3, 4, 5, 6, 7]);
    assert.equal(storage.files.has('atomic.pga.tmp'), false);
    assert.ok(storage.opsLog.some((e) => e.op === 'move' && e.from === 'atomic.pga.tmp' && e.to === 'atomic.pga'));
    coord.close();

    // Write failure mid-way through temp file must leave original untouched and clean up temp file.
    const failingStorage = createAdvancedMockStorage({
      withMove: true,
      maxWriteChunk: 2,
      failWriteAfterChunks: 1,
    });
    failingStorage.files.set('atomic.pga', new Uint8Array([42, 43, 44]));
    const failCoord = createOpfsCoordinator({
      fileName: 'atomic.pga',
      locks: createMockWebLocks(),
      storage: failingStorage,
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    await assert.rejects(() => failCoord.writeBytes(new Uint8Array([1, 2, 3, 4, 5])), /simulated write failure/);
    assert.deepEqual([...failingStorage.files.get('atomic.pga')], [42, 43, 44]);
    assert.equal(failingStorage.files.has('atomic.pga.tmp'), false);
    failCoord.close();
  });

  it('without move(), loops full write BEFORE truncate(len) and rejects zero-byte short write', async () => {
    const storage = createAdvancedMockStorage({ withMove: false, maxWriteChunk: 2 });
    storage.files.set('direct.pga', new Uint8Array([10, 11, 12, 13, 14, 15, 16]));
    const coord = createOpfsCoordinator({
      fileName: 'direct.pga',
      locks: createMockWebLocks(),
      storage,
      BroadcastChannel: createMockBroadcastChannelClass(),
    });

    await coord.writeBytes(new Uint8Array([1, 2, 3, 4, 5]));
    assert.deepEqual([...storage.files.get('direct.pga')], [1, 2, 3, 4, 5]);
    const writeOps = storage.opsLog.filter((e) => e.name === 'direct.pga' && (e.op === 'write' || e.op === 'truncate'));
    assert.equal(writeOps[0].op, 'write');
    assert.equal(writeOps.at(-1).op, 'truncate');
    assert.equal(writeOps.at(-1).size, 5);
    assert.equal(writeOps.some((e) => e.op === 'truncate' && e.size === 0), false);
    coord.close();

    const zeroStorage = createAdvancedMockStorage({ withMove: false, returnZeroWrite: true });
    const zeroCoord = createOpfsCoordinator({
      fileName: 'zero.pga',
      locks: createMockWebLocks(),
      storage: zeroStorage,
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    await assert.rejects(() => zeroCoord.writeBytes(new Uint8Array([1, 2, 3])), /Short write/);
    zeroCoord.close();
  });

  it('loops short reads until full size and throws on unexpected 0-byte EOF', async () => {
    const storage = createAdvancedMockStorage({ maxReadChunk: 2 });
    storage.files.set('chunked.pga', new Uint8Array([1, 2, 3, 4, 5, 6, 7]));
    const coord = createOpfsCoordinator({
      fileName: 'chunked.pga',
      locks: createMockWebLocks(),
      storage,
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    const out = await coord.readBytes();
    assert.deepEqual([...out], [1, 2, 3, 4, 5, 6, 7]);
    assert.ok(storage.opsLog.filter((e) => e.op === 'read').length >= 4);
    coord.close();

    const eofStorage = createAdvancedMockStorage({ maxReadChunk: 2, returnZeroReadAfter: 1 });
    eofStorage.files.set('eof.pga', new Uint8Array([1, 2, 3, 4, 5]));
    const eofCoord = createOpfsCoordinator({
      fileName: 'eof.pga',
      locks: createMockWebLocks(),
      storage: eofStorage,
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    await assert.rejects(() => eofCoord.readBytes(), /unexpected EOF/i);
    eofCoord.close();
  });

  it('validates BroadcastChannel versions, marks stale for fresh-tab lower version, and isolates throwing listeners', () => {
    const BC = createMockBroadcastChannelClass();
    const seen = [];
    const coord = new OpfsCoordinator({
      fileName: 'bc.pga',
      tabId: 'tab-main',
      BroadcastChannel: BC,
      onChange: () => {
        throw new Error('listener boom');
      },
    });
    coord.onChange((msg) => seen.push(msg));
    coord.version = 5;
    coord.stale = false;

    const peer = new BC(coord.channelName);
    for (const badVersion of [Infinity, -Infinity, Number.NaN, -1, 1.5, '6', null, undefined]) {
      peer.postMessage({
        type: 'db-changed',
        fileName: 'bc.pga',
        tabId: 'tab-other',
        version: badVersion,
      });
    }
    assert.equal(coord.version, 5);
    assert.equal(coord.stale, false);
    assert.equal(seen.length, 0);

    // Fresh tab restarted at version 1 while we are at 5: must still mark stale and keep version=5.
    peer.postMessage({
      type: 'db-changed',
      fileName: 'bc.pga',
      tabId: 'tab-fresh',
      version: 1,
    });
    assert.equal(coord.version, 5);
    assert.equal(coord.stale, true);
    assert.equal(seen.length, 1);
    assert.equal(seen[0].tabId, 'tab-fresh');

    // Higher valid version advances coord.version.
    peer.postMessage({
      type: 'db-changed',
      fileName: 'bc.pga',
      tabId: 'tab-ahead',
      version: 9,
    });
    assert.equal(coord.version, 9);
    assert.equal(coord.stale, true);
    assert.equal(seen.length, 2);

    peer.close();
    coord.close();
  });

  it('detects re-entrant lock acquisition instead of deadlocking', async () => {
    const coord = createOpfsCoordinator({
      fileName: 'reent.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
      lockTimeoutMs: 50,
    });

    await assert.rejects(
      () => coord.withExclusiveLock(async () => {
        await coord.readBytes();
      }),
      /Re-entrant lock acquisition/,
    );
    await assert.rejects(
      () => coord.transact(async () => {
        await coord.writeBytes(new Uint8Array([1]));
      }),
      /Re-entrant lock acquisition/,
    );
    // Coordinator remains usable after rejected re-entrant calls.
    await coord.writeBytes(new Uint8Array([7, 8]));
    assert.deepEqual([...(await coord.readBytes())], [7, 8]);
    coord.close();
  });

  it('does not classify user fn() throwing LockTimeoutError as acquisition timeout', async () => {
    let onTimeoutCalled = false;
    const coord = createOpfsCoordinator({
      fileName: 'user-err.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
      onLockTimeout: () => {
        onTimeoutCalled = true;
        return 'wrong-fallback';
      },
    });

    const userErr = new LockTimeoutError('custom-inner-lock', 12, 'user inner timeout');
    await assert.rejects(
      () => coord.withExclusiveLock(async () => {
        throw userErr;
      }),
      (err) => err === userErr,
    );
    assert.equal(onTimeoutCalled, false);
    coord.close();
  });

  it('clears timeout timer when locks.request throws synchronously', async () => {
    const syncThrowLocks = {
      request() {
        throw new Error('sync lock failure');
      },
    };
    const coord = createOpfsCoordinator({
      fileName: 'syncthrow.pga',
      locks: syncThrowLocks,
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
      lockTimeoutMs: 5000,
    });
    await assert.rejects(() => coord.withExclusiveLock(() => 'nope'), /sync lock failure/);
    coord.close();
  });

  it('falls back to memory without broadcasting when createSyncAccessHandle is unavailable', async () => {
    const BC = createMockBroadcastChannelClass();
    const events = [];
    const coord = createOpfsCoordinator({
      fileName: 'window-thread.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage({ omitSyncAccessHandle: true }),
      BroadcastChannel: BC,
    });
    const peer = new BC(coord.channelName);
    peer.onmessage = (e) => events.push(e.data);

    const w = await coord.writeBytes(new Uint8Array([3, 4, 5]), 'mem');
    assert.equal(w.persistent, false);
    assert.equal(coord.persistent, false);
    assert.deepEqual([...(await coord.readBytes())], [3, 4, 5]);
    assert.equal(events.length, 0, 'tab-local memory fallback must not broadcast db-changed');

    await coord.deleteFile();
    assert.equal(events.length, 0);
    peer.close();
    coord.close();
  });

  it('writeBytes and transact reject Promises on invalid arguments', async () => {
    const coord = createOpfsCoordinator({
      fileName: 'async-args.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    const p1 = coord.writeBytes('not-bytes');
    assert.ok(p1 instanceof Promise);
    await assert.rejects(() => p1, TypeError);

    const p2 = coord.transact('not-a-fn');
    assert.ok(p2 instanceof Promise);
    await assert.rejects(() => p2, TypeError);
    coord.close();
  });

  it('wraps branchDirectory errors in PgarborWasmError and honors ownsCoordinator', async () => {
    const badJsonMod = createMockWasmModule({ branch_directory: () => '{not valid json' });
    const coord = createOpfsCoordinator({
      fileName: 'shared-coord.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    let closeCalls = 0;
    const origClose = coord.close.bind(coord);
    coord.close = () => {
      closeCalls += 1;
      origClose();
    };

    const db1 = await open({ module: badJsonMod, coordinator: coord, ownsCoordinator: false });
    assert.throws(() => db1.branchDirectory(), (err) => err instanceof PgarborWasmError && err.sqlstate === 'XX000');
    db1.close();
    assert.equal(closeCalls, 0, 'ownsCoordinator: false must leave coordinator open');

    const db2 = await open({ module: createMockWasmModule(), coordinator: coord, ownsCoordinator: true });
    db2.close();
    assert.equal(closeCalls, 1, 'ownsCoordinator: true must close coordinator');
  });

  it('ships dedicated opfs-worker.d.ts referenced by package.json exports', () => {
    const pkg = JSON.parse(fs.readFileSync(path.join(PKG_ROOT, 'package.json'), 'utf8'));
    assert.equal(pkg.exports['./opfs-worker'].types, './opfs-worker.d.ts');
    assert.ok(pkg.files.includes('opfs-worker.d.ts'));
    assert.ok(fs.existsSync(path.join(PKG_ROOT, 'opfs-worker.d.ts')));
  });
});
