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

  it('serializes concurrent callers on the same coordinator with WebLocks and FIFO no-locks fallback', async () => {
    // With WebLocks: concurrent exclusive calls on the SAME instance serialize cleanly (no false re-entrancy error).
    const coord = createOpfsCoordinator({
      fileName: 'concurrent-weblocks.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
      lockTimeoutMs: 50,
    });
    let inFlight = 0;
    let maxInFlight = 0;
    const run = (val) => coord.withExclusiveLock(async () => {
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      await new Promise((r) => setTimeout(r, 10));
      inFlight -= 1;
      return val;
    });
    const results = await Promise.all([run('a'), run('b'), run('c')]);
    assert.deepEqual(results, ['a', 'b', 'c']);
    assert.equal(maxInFlight, 1);

    // True nested re-entrancy times out with LockTimeoutError (55P03) instead of deadlocking.
    await assert.rejects(
      () => coord.withExclusiveLock(async () => {
        await coord.readBytes();
      }),
      (err) => err instanceof LockTimeoutError && err.sqlstate === '55P03',
    );
    await coord.writeBytes(new Uint8Array([7, 8]));
    assert.deepEqual([...(await coord.readBytes())], [7, 8]);
    coord.close();

    // Without navigator.locks: FIFO promise-queue mutex serializes concurrent callers in order and recovers from errors.
    const fallback = createOpfsCoordinator({
      fileName: 'concurrent-nolocks.pga',
      locks: null,
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
      lockTimeoutMs: 200,
    });
    const order = [];
    let active = 0;
    let maxActive = 0;
    const p1 = fallback.withExclusiveLock(async () => {
      active += 1;
      maxActive = Math.max(maxActive, active);
      order.push('start-1');
      await new Promise((r) => setTimeout(r, 20));
      order.push('end-1');
      active -= 1;
      throw new Error('boom-1');
    });
    const p2 = fallback.withExclusiveLock(async () => {
      active += 1;
      maxActive = Math.max(maxActive, active);
      order.push('start-2');
      await new Promise((r) => setTimeout(r, 5));
      order.push('end-2');
      active -= 1;
      return 2;
    });
    const p3 = fallback.withExclusiveLock(async () => {
      active += 1;
      maxActive = Math.max(maxActive, active);
      order.push('start-3');
      order.push('end-3');
      active -= 1;
      return 3;
    });
    await assert.rejects(() => p1, /boom-1/);
    assert.equal(await p2, 2);
    assert.equal(await p3, 3);
    assert.equal(maxActive, 1);
    assert.deepEqual(order, ['start-1', 'end-1', 'start-2', 'end-2', 'start-3', 'end-3']);

    // Timeout on fallback mutex works too.
    let releaseBlocker;
    const blocker = fallback.withExclusiveLock(() => new Promise((r) => { releaseBlocker = r; }));
    await assert.rejects(
      () => fallback.withExclusiveLock(() => 'late', { timeoutMs: 20 }),
      (err) => err instanceof LockTimeoutError && err.sqlstate === '55P03',
    );
    releaseBlocker();
    await blocker;
    fallback.close();
  });

  it('guards tmpSyncHandle.close() errors inside catch so cleanup, fallback, and original error survive', async () => {
    const files = new Map();
    files.set('orig.pga', new Uint8Array([9, 9]));
    let removedTmp = false;
    const secErr = new Error('write denied');
    secErr.name = 'SecurityError';
    const storage = {
      async getDirectory() {
        return {
          async getFileHandle(name, fhOpts) {
            if (!files.has(name) && fhOpts && fhOpts.create) {
              files.set(name, new Uint8Array(0));
            }
            return {
              async createSyncAccessHandle() {
                return {
                  write() {
                    throw secErr;
                  },
                  truncate() {},
                  flush() {},
                  close() {
                    throw new Error('close exploded');
                  },
                };
              },
              async move(newName) {
                files.set(newName, files.get(name));
                files.delete(name);
              },
            };
          },
          async removeEntry(name) {
            if (name === 'orig.pga.tmp') removedTmp = true;
            files.delete(name);
          },
        };
      },
    };
    const coord = createOpfsCoordinator({
      fileName: 'orig.pga',
      locks: createMockWebLocks(),
      storage,
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    const res = await coord.writeBytes(new Uint8Array([1, 2, 3]), 'fallback');
    assert.equal(removedTmp, true, '.tmp file must be cleaned up even when close() throws');
    assert.equal(res.persistent, false, 'memory fallback must still run on SecurityError');
    assert.deepEqual([...(await coord.readBytes())], [1, 2, 3]);
    assert.deepEqual([...files.get('orig.pga')], [9, 9]);
    coord.close();

    // Non-access-denied error must not be masked by close() throwing.
    const ioErr = new Error('original disk io error');
    const ioStorage = {
      async getDirectory() {
        return {
          async getFileHandle() {
            return {
              async createSyncAccessHandle() {
                return {
                  write() { throw ioErr; },
                  truncate() {},
                  flush() {},
                  close() { throw new Error('secondary close error'); },
                };
              },
              async move() {},
            };
          },
          async removeEntry() {},
        };
      },
    };
    const ioCoord = createOpfsCoordinator({
      fileName: 'io.pga',
      locks: createMockWebLocks(),
      storage: ioStorage,
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    await assert.rejects(() => ioCoord.writeBytes(new Uint8Array([4, 5])), (err) => err === ioErr);
    ioCoord.close();
  });

  it('guards BroadcastChannel constructor and postMessage failures without failing committed writes', async () => {
    class ThrowingCtorBC {
      constructor() {
        throw new Error('BroadcastChannel blocked');
      }
    }
    const c1 = createOpfsCoordinator({
      fileName: 'bc-ctor.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage({ withMove: true }),
      BroadcastChannel: ThrowingCtorBC,
    });
    const w1 = await c1.writeBytes(new Uint8Array([1, 2]), 'ctor-ok');
    assert.equal(w1.persistent, true);
    c1.close();

    class ThrowingPostBC {
      constructor() {
        this.onmessage = null;
      }
      postMessage() {
        throw new Error('channel closed');
      }
      close() {
        throw new Error('close failed');
      }
    }
    const storage = createAdvancedMockStorage({ withMove: true });
    const c2 = createOpfsCoordinator({
      fileName: 'bc-post.pga',
      locks: createMockWebLocks(),
      storage,
      BroadcastChannel: ThrowingPostBC,
    });
    const w2 = await c2.writeBytes(new Uint8Array([8, 9]), 'post-ok');
    assert.equal(w2.persistent, true);
    assert.deepEqual([...storage.files.get('bc-post.pga')], [8, 9]);
    c2.close();
  });

  it('closes owned coordinator when open() fails in assertModule() or importBytes()', async () => {
    const makeCoord = () => {
      const c = createOpfsCoordinator({
        fileName: 'open-fail.pga',
        locks: createMockWebLocks(),
        storage: createAdvancedMockStorage(),
        BroadcastChannel: createMockBroadcastChannelClass(),
      });
      let closed = 0;
      const orig = c.close.bind(c);
      c.close = () => { closed += 1; orig(); };
      return { coord: c, getClosed: () => closed };
    };

    const owned1 = makeCoord();
    await assert.rejects(
      () => open({ module: {}, coordinator: owned1.coord }),
      TypeError,
    );
    assert.equal(owned1.getClosed(), 1);

    const owned2 = makeCoord();
    await assert.rejects(
      () => open({
        module: createMockWasmModule({ open_image: () => { throw new Error('corrupt image'); } }),
        bytes: new Uint8Array([1, 2]),
        coordinator: owned2.coord,
      }),
      /corrupt image/,
    );
    assert.equal(owned2.getClosed(), 1);

    const shared = makeCoord();
    await assert.rejects(
      () => open({
        module: createMockWasmModule({ open_image: () => { throw new Error('corrupt image'); } }),
        bytes: new Uint8Array([1, 2]),
        coordinator: shared.coord,
        ownsCoordinator: false,
      }),
      /corrupt image/,
    );
    assert.equal(shared.getClosed(), 0);
    shared.coord.close();

    const ownedCreateFail = makeCoord();
    await assert.rejects(
      () => open({
        createModule: async () => { throw new Error('factory boom'); },
        coordinator: ownedCreateFail.coord,
      }),
      /factory boom/,
    );
    assert.equal(ownedCreateFail.getClosed(), 1);

    const ownedMissing = makeCoord();
    await assert.rejects(
      () => open({ coordinator: ownedMissing.coord }),
      TypeError,
    );
    assert.equal(ownedMissing.getClosed(), 1);

    const sharedCreateFail = makeCoord();
    await assert.rejects(
      () => open({
        createModule: async () => { throw new Error('factory boom'); },
        coordinator: sharedCreateFail.coord,
        ownsCoordinator: false,
      }),
      /factory boom/,
    );
    assert.equal(sharedCreateFail.getClosed(), 0);
    sharedCreateFail.coord.close();
  });

  it('wraps version at MAX_SAFE_INTEGER and preserves stale flag on concurrent broadcast during read', async () => {
    const BC = createMockBroadcastChannelClass();
    const storage = createAdvancedMockStorage({ withMove: true });
    const coord = createOpfsCoordinator({
      fileName: 'edge.pga',
      tabId: 'tab-a',
      locks: createMockWebLocks(),
      storage,
      BroadcastChannel: BC,
    });
    coord.version = Number.MAX_SAFE_INTEGER;
    const res = await coord.writeBytes(new Uint8Array([1]), 'wrap');
    assert.equal(Number.isSafeInteger(res.version), true);
    assert.equal(res.version, 1);

    const peer = new BC(coord.channelName);
    let injected = false;
    const origGetDir = storage.getDirectory.bind(storage);
    storage.getDirectory = async () => {
      if (!injected) {
        injected = true;
        peer.postMessage({ type: 'db-changed', fileName: 'edge.pga', tabId: 'tab-b', version: 2 });
      }
      return origGetDir();
    };
    await coord.readBytes();
    assert.equal(coord.stale, true, 'broadcast arriving during readBytes() must keep stale=true');
    peer.close();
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

  it('honors explicit { onTimeout: null } to disable coordinator onLockTimeout', async () => {
    for (const mode of ['weblocks', 'fallback']) {
      let defaultCalls = 0;
      let overrideCalls = 0;
      const coord = createOpfsCoordinator({
        fileName: `timeout-null-${mode}.pga`,
        locks: mode === 'weblocks' ? createMockWebLocks() : null,
        storage: createAdvancedMockStorage(),
        BroadcastChannel: createMockBroadcastChannelClass(),
        lockTimeoutMs: 15,
        onLockTimeout: () => {
          defaultCalls += 1;
          return 'default-fallback';
        },
      });
      let releaseBlocker;
      const blocker = coord.withExclusiveLock(() => new Promise((r) => { releaseBlocker = r; }));

      // Omitting onTimeout still invokes coordinator default handler.
      assert.equal(await coord.withExclusiveLock(() => 'late'), 'default-fallback');
      assert.equal(defaultCalls, 1);

      // Explicit { onTimeout: null } disables the default handler and rejects with LockTimeoutError.
      await assert.rejects(
        () => coord.withExclusiveLock(() => 'late', { onTimeout: null }),
        (err) => err instanceof LockTimeoutError && err.sqlstate === '55P03',
      );
      assert.equal(defaultCalls, 1);

      // Explicit function override runs instead of default handler.
      assert.equal(
        await coord.withExclusiveLock(() => 'late', {
          onTimeout: () => {
            overrideCalls += 1;
            return 'override-fallback';
          },
        }),
        'override-fallback',
      );
      assert.equal(overrideCalls, 1);
      assert.equal(defaultCalls, 1);

      releaseBlocker();
      await blocker;
      coord.close();
    }
  });

  it('rejects non-function/non-null options.onTimeout with TypeError and keeps undefined inheriting', async () => {
    for (const mode of ['weblocks', 'fallback']) {
      let defaultCalls = 0;
      const coord = createOpfsCoordinator({
        fileName: `timeout-type-${mode}.pga`,
        locks: mode === 'weblocks' ? createMockWebLocks() : null,
        storage: createAdvancedMockStorage(),
        BroadcastChannel: createMockBroadcastChannelClass(),
        lockTimeoutMs: 15,
        onLockTimeout: () => {
          defaultCalls += 1;
          return 'inherited';
        },
      });
      for (const bad of ['bad', false, 123, {}]) {
        await assert.rejects(() => coord.withExclusiveLock(() => 'x', { onTimeout: bad }), TypeError);
      }
      let releaseBlocker;
      const blocker = coord.withExclusiveLock(() => new Promise((r) => { releaseBlocker = r; }));
      assert.equal(await coord.withExclusiveLock(() => 'late', { onTimeout: undefined }), 'inherited');
      assert.equal(defaultCalls, 1);
      releaseBlocker();
      await blocker;
      coord.close();
    }
  });

  it('drains queued fallback waiters and rejects post-close acquisitions on close()', async () => {
    // Fallback mutex queue drained immediately on close() (even with long timeoutMs).
    const fb = createOpfsCoordinator({
      fileName: 'close-drain-fb.pga',
      locks: null,
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
      lockTimeoutMs: 60_000,
    });
    let releaseFb;
    let waiterRan = false;
    const holder = fb.withExclusiveLock(() => new Promise((r) => { releaseFb = r; }));
    const queued1 = fb.withExclusiveLock(() => { waiterRan = true; return 1; });
    const queued2 = fb.withExclusiveLock(() => { waiterRan = true; return 2; });
    fb.close();
    await assert.rejects(() => queued1, /OpfsCoordinator is closed/);
    await assert.rejects(() => queued2, /OpfsCoordinator is closed/);
    releaseFb();
    await holder;
    assert.equal(waiterRan, false);

    // WebLocks acquisition completing after close() must not invoke fn().
    const wl = createOpfsCoordinator({
      fileName: 'close-drain-wl.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
      lockTimeoutMs: 5_000,
    });
    let releaseWl;
    let markEntered;
    const holderEntered = new Promise((r) => { markEntered = r; });
    let wlWaiterRan = false;
    const wlHolder = wl.withExclusiveLock(() => new Promise((r) => {
      releaseWl = r;
      markEntered();
    }));
    await holderEntered;
    const wlQueued = wl.withExclusiveLock(() => { wlWaiterRan = true; return 1; });
    wl.close();
    releaseWl();
    await wlHolder;
    await assert.rejects(() => wlQueued, /OpfsCoordinator is closed/);
    assert.equal(wlWaiterRan, false);
  });

  it('aborts pending WebLocks AbortControllers immediately on close() without firing onLockTimeout', async () => {
    let timeoutHandlerCalls = 0;
    const coord = createOpfsCoordinator({
      fileName: 'close-abort-wl.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
      lockTimeoutMs: 60_000,
      onLockTimeout: () => {
        timeoutHandlerCalls += 1;
        return 'should-not-run';
      },
    });
    let releaseHolder;
    let markEntered;
    const entered = new Promise((r) => { markEntered = r; });
    const holder = coord.withExclusiveLock(() => new Promise((r) => {
      releaseHolder = r;
      markEntered();
    }));
    await entered;

    let waiterRan = false;
    const queued = coord.withExclusiveLock(() => {
      waiterRan = true;
      return 'nope';
    });
    // Close BEFORE releasing holder: pending AbortController must reject waiter immediately.
    coord.close();
    await assert.rejects(() => queued, /OpfsCoordinator is closed/);
    assert.equal(waiterRan, false);
    assert.equal(timeoutHandlerCalls, 0);

    releaseHolder();
    await holder;
  });

  it('guards withLock/withExclusiveLock/withSharedLock against null options', async () => {
    const coord = createOpfsCoordinator({
      fileName: 'null-opts.pga',
      locks: createMockWebLocks(),
      storage: createAdvancedMockStorage(),
      BroadcastChannel: createMockBroadcastChannelClass(),
    });
    assert.equal(await coord.withLock('exclusive', () => 'direct', null), 'direct');
    assert.equal(await coord.withExclusiveLock(() => 'excl', null), 'excl');
    assert.equal(await coord.withSharedLock(() => 'shared', null), 'shared');
    coord.close();
  });

  it('ships dedicated opfs-worker.d.ts referenced by package.json exports', () => {
    const pkg = JSON.parse(fs.readFileSync(path.join(PKG_ROOT, 'package.json'), 'utf8'));
    assert.equal(pkg.exports['./opfs-worker'].types, './opfs-worker.d.ts');
    assert.ok(pkg.files.includes('opfs-worker.d.ts'));
    assert.ok(fs.existsSync(path.join(PKG_ROOT, 'opfs-worker.d.ts')));
  });
});
