'use strict';
// Zero-dependency unit tests for Audit 4 P1 fixes and Drizzle/Prisma driver adapters.
const test = require('node:test');
const assert = require('node:assert/strict');

const pgarbor = require('..');
const testing = require('../testing');
const { createDrizzleAdapter, createPrismaAdapter, mapPgOidToPrismaType } = require('../adapter');

function makeFakeConnection(handler) {
  const calls = [];
  let closed = false;
  return {
    calls,
    branch: 'main',
    get closed() { return closed; },
    exec(sql) {
      calls.push({ kind: 'exec', sql });
      return handler ? handler('exec', sql, []) : { columns: [], rows: [], tag: sql, rowCount: 0, all: [] };
    },
    execParams(sql, params) {
      calls.push({ kind: 'execParams', sql, params });
      return handler ? handler('execParams', sql, params) : { columns: [], rows: [], tag: 'OK', rowCount: 1, all: [] };
    },
    close() {
      closed = true;
      calls.push({ kind: 'close' });
    },
  };
}

test('encodeParam hex-encodes Buffer and Uint8Array without NUL truncation', () => {
  assert.strictEqual(pgarbor.encodeParam(null), null);
  assert.strictEqual(pgarbor.encodeParam(undefined), null);
  assert.strictEqual(pgarbor.encodeParam(true), 'true');
  assert.strictEqual(pgarbor.encodeParam(false), 'false');
  assert.strictEqual(pgarbor.encodeParam(42), '42');
  assert.strictEqual(pgarbor.encodeParam(99n), '99');
  assert.strictEqual(pgarbor.encodeParam(Buffer.from([0x00, 0x01, 0xff, 0x61])), '\\x0001ff61');
  assert.strictEqual(pgarbor.encodeParam(new Uint8Array([0xde, 0xad, 0xbe, 0xef])), '\\xdeadbeef');
  const view = new Uint8Array([0x00, 0xaa, 0xbb, 0xcc]).subarray(1, 3);
  assert.strictEqual(pgarbor.encodeParam(view), '\\xaabb');
});

test('branchUrl preserves existing options= params and replaces prior branch', () => {
  assert.strictEqual(
    pgarbor.branchUrl(
      'postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable&options=-c%20statement_timeout%3D5000',
      'feat/1',
      { mode: 'options' },
    ),
    'postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable&options=-c%20statement_timeout%3D5000%20-c%20pgarbor.branch%3Dfeat%2F1',
  );
  assert.strictEqual(
    pgarbor.branchUrl(
      'postgres://postgres@127.0.0.1:5432/app?options=-c%20work_mem%3D8MB%20-c%20pgarbor.branch%3Dold#frag',
      'next',
      { mode: 'options' },
    ),
    'postgres://postgres@127.0.0.1:5432/app?options=-c%20work_mem%3D8MB%20-c%20pgarbor.branch%3Dnext#frag',
  );
});

test('createBranchHarness keeps parent open for { memory: true }', () => {
  const origConnect = pgarbor.connect;
  const events = [];
  const fakeParent = {
    branch: 'main',
    withEphemeralBranch() {},
    createBranch(name, from) { events.push(['createBranch', name, from]); },
    deleteBranch(name) { events.push(['deleteBranch', name]); },
    _openBranchSession(name) {
      events.push(['openBranchSession', name]);
      return {
        branch: name,
        exec(sql) { events.push(['exec', name, sql]); return { rows: [['1']] }; },
        execParams(sql, params) { return { rows: [[String(params[0])]] }; },
        close() { events.push(['closeChild', name]); },
      };
    },
    close() { events.push(['closeParent']); },
  };
  pgarbor.connect = (file, opts) => {
    events.push(['connect', file, Boolean(opts.memory)]);
    return fakeParent;
  };
  try {
    const h = testing.createBranchHarness('', { memory: true });
    h.setup();
    const br = h.branch();
    assert.deepStrictEqual(h.exec('SELECT 1').rows, [['1']]);
    h.teardown();
    assert.deepStrictEqual(events, [
      ['connect', '', true],
      ['createBranch', br, 'main'],
      ['openBranchSession', br],
      ['exec', br, 'SELECT 1'],
      ['closeChild', br],
      ['deleteBranch', br],
      ['closeParent'],
    ]);
  } finally {
    pgarbor.connect = origConnect;
  }
});

test('Drizzle adapter supports query, objects, drizzleCallback methods, and nested transactions', async () => {
  const conn = makeFakeConnection((kind, sql, params) => {
    if (sql.startsWith('SELECT')) {
      return {
        columns: ['id', 'name'],
        rows: [['1', 'alice'], ['2', 'bob']],
        tag: 'SELECT 2',
        rowCount: 2,
        all: [{ columns: [{ name: 'id', type_oid: 23 }, { name: 'name', type_oid: 25 }], rows: [['1', 'alice'], ['2', 'bob']], tag: 'SELECT 2' }],
      };
    }
    return { columns: [], rows: [], tag: sql, rowCount: kind === 'execParams' ? 1 : -1, all: [] };
  });
  const adapter = createDrizzleAdapter(conn);
  assert.strictEqual(adapter.provider, 'pg');

  const q = await adapter.query('SELECT id, name FROM users WHERE id > $1', [0]);
  assert.deepStrictEqual(q.columns, ['id', 'name']);
  assert.deepStrictEqual(q.rows, [['1', 'alice'], ['2', 'bob']]);

  const objs = await adapter.queryObjects('SELECT id, name FROM users');
  assert.deepStrictEqual(objs, [{ id: '1', name: 'alice' }, { id: '2', name: 'bob' }]);

  assert.deepStrictEqual((await adapter.drizzleCallback('SELECT 1', [], 'get')).rows, ['1', 'alice']);
  assert.deepStrictEqual((await adapter.drizzleCallback('SELECT 1', [], 'all')).rows.length, 2);
  assert.deepStrictEqual((await adapter.drizzleCallback('SELECT 1', [], 'values')).rows.length, 2);
  assert.strictEqual((await adapter.drizzleCallback('INSERT INTO t VALUES ($1)', [Buffer.from([0x00, 0x0f])], 'execute')).rowCount, 1);

  const lastParams = conn.calls.at(-1).params;
  assert.deepStrictEqual(lastParams, ['\\x000f']);

  await adapter.transaction(async (tx) => {
    await tx.execute('INSERT INTO t VALUES ($1)', [1]);
    await assert.rejects(
      tx.transaction(async () => { throw new Error('inner fail'); }),
      /inner fail/,
    );
  });
  const sqls = conn.calls.filter((c) => c.kind === 'exec').map((c) => c.sql);
  assert.ok(sqls.includes('BEGIN'));
  assert.ok(sqls.includes('SAVEPOINT pga_sp_1'));
  assert.ok(sqls.includes('ROLLBACK TO SAVEPOINT pga_sp_1'));
  assert.ok(sqls.includes('RELEASE SAVEPOINT pga_sp_1'));
  assert.ok(sqls.includes('COMMIT'));

  assert.throws(() => testing.createBranchHarness('x.pga', { prefix: '-bad' }), TypeError);
  assert.throws(() => testing.createBranchHarness('x.pga', { prefix: '' }), TypeError);
  assert.throws(() => testing.withBranchTest('x.pga', () => {}, { prefix: 'bad\x01' }), TypeError);

  await adapter.close();
  assert.strictEqual(conn.closed, true);
});

test('Prisma adapter supports queryRaw, executeRaw, executeScript, and transactions', async () => {
  const conn = makeFakeConnection((kind, sql) => {
    if (sql.startsWith('SELECT')) {
      return {
        columns: ['id', 'payload'],
        rows: [['42', '\\x00']],
        tag: 'SELECT 1',
        rowCount: 1,
        all: [{ columns: [{ name: 'id', type_oid: 23 }, { name: 'payload', type_oid: 17 }], rows: [['42', '\\x00']], tag: 'SELECT 1' }],
      };
    }
    return { columns: [], rows: [], tag: sql, rowCount: 3, all: [] };
  });
  const adapter = createPrismaAdapter(conn);
  assert.strictEqual(adapter.provider, 'postgres');

  const raw = await adapter.queryRaw({ sql: 'SELECT id, payload FROM items WHERE id = $1', args: [42] });
  assert.deepStrictEqual(raw.columnNames, ['id', 'payload']);
  assert.deepStrictEqual(raw.columnTypes, [mapPgOidToPrismaType(23), mapPgOidToPrismaType(17)]);
  assert.deepStrictEqual(raw.rows, [['42', '\\x00']]);

  assert.strictEqual(await adapter.executeRaw({ sql: 'DELETE FROM items WHERE id > $1', args: [0] }), 3);
  await adapter.executeScript('CREATE TABLE x(id int)');

  const tx = await adapter.startTransaction('serializable');
  await tx.executeRaw({ sql: 'INSERT INTO x VALUES ($1)', args: [1] });
  await tx.commit();
  await tx.commit(); // idempotent

  const tx2 = await adapter.startTransaction();
  await tx2.rollback();

  await assert.rejects(adapter.startTransaction('bogus'), TypeError);

  const sqls = conn.calls.filter((c) => c.kind === 'exec').map((c) => c.sql);
  assert.ok(sqls.includes('BEGIN ISOLATION LEVEL SERIALIZABLE'));
  assert.ok(sqls.includes('COMMIT'));
  assert.ok(sqls.includes('BEGIN'));
  assert.ok(sqls.includes('ROLLBACK'));

  await adapter.dispose();
  assert.strictEqual(conn.closed, true);
});

test('Drizzle adapter keeps txDepth balanced when BEGIN or SAVEPOINT fails', async () => {
  let failNextBegin = true;
  let failNextSavepoint = true;
  const conn = makeFakeConnection((kind, sql) => {
    if (sql === 'BEGIN' && failNextBegin) {
      failNextBegin = false;
      throw new Error('begin failed');
    }
    if (sql === 'SAVEPOINT pga_sp_1' && failNextSavepoint) {
      failNextSavepoint = false;
      throw new Error('savepoint failed');
    }
    return { columns: [], rows: [], tag: sql, rowCount: 0, all: [] };
  });
  const adapter = createDrizzleAdapter(conn);

  await assert.rejects(() => adapter.transaction(async () => 'never'), /begin failed/);
  await adapter.transaction(async (tx) => {
    await assert.rejects(() => tx.transaction(async () => 'never'), /savepoint failed/);
    await tx.transaction(async (inner) => {
      await inner.execute('SELECT 1');
    });
  });

  const sqls = conn.calls.filter((c) => c.kind === 'exec').map((c) => c.sql);
  assert.deepStrictEqual(sqls, [
    'BEGIN',
    'BEGIN',
    'SAVEPOINT pga_sp_1',
    'SAVEPOINT pga_sp_1',
    'SELECT 1',
    'RELEASE SAVEPOINT pga_sp_1',
    'COMMIT',
  ]);
});
