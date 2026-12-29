'use strict';
const test = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { execFileSync } = require('node:child_process');

const root = path.resolve(__dirname, '..', '..', '..');
const ext = process.platform === 'darwin' ? 'dylib' : 'so';
if (!process.env.PGARBOR_LIB) {
  execFileSync('cargo', ['build', '-p', 'pgarbor-ffi'], { cwd: root, stdio: 'inherit' });
  process.env.PGARBOR_LIB = path.join(root, 'target', 'debug', `libpgarbor_ffi.${ext}`);
}
const pgarbor = require('..');
const { withBranchTest, createBranchHarness } = require('../testing');

test('create/insert/select, duplicate key, reopen', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pga-node-'));
  const file = path.join(dir, 'n.pga');
  try {
    let c = pgarbor.connect(file);
    assert.deepStrictEqual(c.exec('SELECT 1 AS one').rows, [['1']]);
    c.exec('CREATE TABLE t(id int primary key, n text)');
    assert.strictEqual(c.exec("INSERT INTO t VALUES (1,'a'),(2,NULL)").rowCount, 2);
    const r = c.exec('SELECT id, n FROM t ORDER BY id');
    assert.deepStrictEqual(r.columns, ['id', 'n']);
    assert.deepStrictEqual(r.rows, [['1', 'a'], ['2', null]]);
    assert.throws(() => c.exec("INSERT INTO t VALUES (1,'dup')"), (e) => e.sqlstate === '23505');
    assert.deepStrictEqual(c.exec('SELECT count(*) FROM t').rows, [['2']]);
    c.close();

    c = pgarbor.connect(file, { create: false });
    assert.deepStrictEqual(c.exec('SELECT n FROM t WHERE id = 1').rows, [['a']]);
    c.close();
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('execParams, snapshots, diff, reset, undo, compact', () => {
  const c = pgarbor.connect('', { memory: true });
  try {
    const p = c.execParams('SELECT $1::int + 1 AS v, $2::text AS n, $3::bool AS b', [41, null, true]);
    assert.deepStrictEqual(p.columns, ['v', 'n', 'b']);
    assert.deepStrictEqual(p.rows, [['42', null, 't']]);
    assert.deepStrictEqual(c.execParams('SELECT 7 AS seven', []).rows, [['7']]);

    c.exec('CREATE TABLE items(id int primary key)');
    c.createSnapshot('main', 'v1');
    c.createBranchFromSnapshot('from-snap', 'main', 'v1');
    const dir = c.branchDirectory();
    const mainEntry = dir.find((e) => e.name === 'main');
    assert.ok(mainEntry, 'main in branchDirectory');
    assert.ok(mainEntry.snapshots.some((s) => s.label === 'v1'), 'snapshot v1 in directory');
    assert.ok(dir.some((e) => e.name === 'from-snap' && e.from === 'main'));

    c.createBranch('feat', 'main');
    const feat = c._openBranchSession('feat');
    feat.exec('CREATE TABLE feat_only(x int)');
    feat.close();

    const diff = c.diffBranch('feat', 'main');
    assert.strictEqual(diff.branch, 'feat');
    assert.strictEqual(diff.against, 'main');
    assert.ok(diff.rendered.includes('+ table public.feat_only'));
    assert.ok(diff.schema.some((s) => s.kind === 'added' && s.name === 'public.feat_only'));

    c.undoBranch('feat', { to: 'main', undoBackup: 'feat-bak' });
    assert.strictEqual(c.diffBranch('feat', 'main').schema.length, 0);
    assert.ok(c.branches().includes('feat-bak'));

    c.resetBranch('feat', 'feat-bak');
    assert.ok(c.diffBranch('feat', 'main').schema.some((s) => s.name === 'public.feat_only'));

    c.compact();
  } finally {
    c.close();
  }
});

test('withEphemeralBranch cleans up on sync throw, rejected promise, and normal return', async () => {
  const c = pgarbor.connect('', { memory: true });
  try {
    let seen = '';
    const out = c.withEphemeralBranch((br) => {
      seen = br.branch;
      br.exec('CREATE TABLE temp_sync(id int)');
      assert.ok(c.branches().includes(seen));
      return 99;
    });
    assert.strictEqual(out, 99);
    assert.ok(!c.branches().includes(seen));

    let thrownName = '';
    assert.throws(() => {
      c.withEphemeralBranch((br) => {
        thrownName = br.branch;
        throw new Error('sync boom');
      });
    }, /sync boom/);
    assert.ok(!c.branches().includes(thrownName));

    let rejectedName = '';
    await assert.rejects(
      c.withEphemeralBranch(async (br) => {
        rejectedName = br.branch;
        await Promise.resolve();
        throw new Error('async boom');
      }),
      /async boom/,
    );
    assert.ok(!c.branches().includes(rejectedName));
  } finally {
    c.close();
  }
});

test('branchUrl matches Wave 30 wire routing', () => {
  assert.strictEqual(
    pgarbor.branchUrl('postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable', 'feat/login'),
    'postgres://postgres@127.0.0.1:5432/postgres%40feat%2Flogin?sslmode=disable',
  );
  assert.strictEqual(
    pgarbor.branchUrl('postgres://postgres@127.0.0.1:5432/app%40old?sslmode=disable', 'new-branch'),
    'postgres://postgres@127.0.0.1:5432/app%40new-branch?sslmode=disable',
  );
  assert.strictEqual(
    pgarbor.branchUrl('postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable', 'feat/1', { mode: 'options' }),
    'postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable&options=-c%20pgarbor.branch%3Dfeat%2F1',
  );
});

test('testing helpers withBranchTest and createBranchHarness', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pga-node-harness-'));
  const file = path.join(dir, 'h.pga');
  try {
    const seed = pgarbor.connect(file);
    seed.exec('CREATE TABLE t(id int primary key)');
    seed.close();

    let scratchName = '';
    await withBranchTest(file, async (br) => {
      scratchName = br.branch;
      br.exec('INSERT INTO t VALUES (10)');
      assert.deepStrictEqual(br.exec('SELECT count(*) FROM t').rows, [['1']]);
    });
    const check = pgarbor.connect(file, { create: false });
    assert.ok(!check.branches().includes(scratchName));
    assert.deepStrictEqual(check.exec('SELECT count(*) FROM t').rows, [['0']]);

    const harness = createBranchHarness(check);
    harness.setup();
    const hName = harness.branch();
    assert.ok(check.branches().includes(hName));
    harness.exec('INSERT INTO t VALUES (20)');
    assert.deepStrictEqual(harness.execParams('SELECT id FROM t WHERE id = $1::int', [20]).rows, [['20']]);
    harness.teardown();
    assert.ok(!check.branches().includes(hName));
    check.close();

    const fileHarness = createBranchHarness(file);
    fileHarness.setup();
    const fName = fileHarness.branch();
    fileHarness.exec('INSERT INTO t VALUES (30)');
    fileHarness.teardown();
    const after = pgarbor.connect(file, { create: false });
    assert.ok(!after.branches().includes(fName));
    after.close();
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
