// Loads the wasm build in Node and runs real SQL. Usage: node demo/test-node.mjs
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import assert from 'node:assert';

const dir = join(dirname(fileURLToPath(import.meta.url)), 'web', 'pkg');
const { default: init, exec, exec_params, version, fork_branch, switch_branch } = await import(join(dir, 'pgarbor_wasm.js'));
await init({ module_or_path: readFileSync(join(dir, 'pgarbor_wasm_bg.wasm')) });

const run = (sql) => JSON.parse(exec(sql));
const ver = version();
console.log('engine', ver);
assert.strictEqual(ver, '18.7');

const bind = (sql, values) => JSON.parse(exec_params(sql, values));
const title = "O'Brien · café 🌱";
assert.deepStrictEqual(bind("SELECT $1::text, $2::int + $2::int, $3::text", [title, "21", null]).results[0].rows, [[title, "42", null]]);
assert.strictEqual(bind("SELECT 1; SELECT 2", []).ok, false);
assert.strictEqual(bind("SELECT $1::int", []).ok, false);
assert.strictEqual(bind("SELECT $1::text", [false]).error.sqlstate, "22023");
assert.deepStrictEqual(bind("SELECT $1::text", [""]).results[0].rows, [[""]]);
console.log("Bound text, NULL, repeated parameters and error recovery OK");

let r = run('SELECT 1 AS one');
assert.strictEqual(r.ok, true);
assert.deepStrictEqual(r.results[0].rows, [['1']]);

assert.ok(run('CREATE TABLE t(id int primary key, n text)').ok);
assert.strictEqual(run("INSERT INTO t VALUES (1,'a'),(2,NULL)").results[0].tag, 'INSERT 0 2');

r = run('SELECT id, n FROM t ORDER BY id');
assert.strictEqual(r.ok, true);
assert.deepStrictEqual(r.results[0].rows, [['1', 'a'], ['2', null]]);

r = run("INSERT INTO t VALUES (1,'dup')");
assert.strictEqual(r.ok, false);
assert.strictEqual(r.error.sqlstate, '23505');
assert.strictEqual(run('SELECT count(*) FROM t').results[0].rows[0][0], '2');
// Exercise the browser entropy backend used by the executor's SCRAM salt.
const role = run("CREATE ROLE wasm_fixture PASSWORD 'demo-only-fixture'");
assert.ok(role.ok, role.error?.message);
assert.strictEqual(role.results[0].tag, 'CREATE ROLE');

r = run('SELEC 1');
assert.strictEqual(r.ok, false);
assert.strictEqual(r.error.sqlstate, '42601');
r = run('SELECT count(*) FROM t');
assert.strictEqual(r.ok, true);
assert.strictEqual(r.results[0].rows[0][0], '2');

console.log('wasm node smoke OK');

assert.ok(JSON.parse(fork_branch('preview', 'main')).ok);
assert.ok(JSON.parse(switch_branch('preview')).ok);
assert.ok(run('DELETE FROM t').ok);
assert.ok(run('BEGIN').ok);
assert.equal(JSON.parse(switch_branch('main')).error.sqlstate, '25001');
assert.ok(run('ROLLBACK').ok);
assert.deepStrictEqual(run('SELECT count(*) FROM t').results[0].rows, [['0']]);
assert.ok(JSON.parse(switch_branch('main')).ok);
assert.deepStrictEqual(run('SELECT count(*) FROM t').results[0].rows, [['2']]);
console.log('branch isolation OK');

// A file copy keeps all branches, independently of the active session.
const source = await import(join(dir, 'pgarbor_wasm.js'));
assert.ok(run('BEGIN').ok);
assert.throws(() => source.save_image(), /roll back/);
assert.ok(run('ROLLBACK').ok);
assert.equal(JSON.parse(source.create_snapshot('main', 'original')).ok, true);
assert.equal(JSON.parse(source.create_snapshot('main', 'original')).ok, false);
assert.equal(JSON.parse(source.create_snapshot('main', 'bad label')).error.sqlstate, '42602');
assert.ok(run('BEGIN').ok);
assert.equal(JSON.parse(source.create_snapshot('main', 'blocked')).error.sqlstate, '25001');
assert.equal(JSON.parse(source.fork_snapshot('blocked', 'main', 'original')).error.sqlstate, '25001');
assert.ok(run('ROLLBACK').ok);
assert.ok(run("UPDATE t SET n = 'new' WHERE id = 1").ok);
const bytes = source.save_image();
assert.ok(bytes.length > 0);
assert.throws(() => source.open_image(bytes), /fresh instance/);
const reopened = await import(join(dir, 'pgarbor_wasm.js') + '?reopened');
await reopened.default({module_or_path: readFileSync(join(dir, 'pgarbor_wasm_bg.wasm'))});
assert.throws(() => reopened.open_image(new Uint8Array([1,2,3])));
assert.deepStrictEqual(reopened.open_image(bytes), ['main','preview']);
const count = () => JSON.parse(reopened.exec('SELECT count(*) FROM t')).results[0].rows;
assert.deepStrictEqual(count(), [['2']]);
assert.ok(JSON.parse(reopened.switch_branch('preview')).ok);
assert.deepStrictEqual(count(), [['0']]);
console.log('Browser database file round trip OK', bytes.length, 'bytes');

const directory = () => JSON.parse(reopened.branch_directory());
assert.equal(directory()[0].snapshots.length, 1);
assert.equal(directory()[0].snapshots[0].label, 'original');
assert.match(directory()[0].snapshots[0].sequence, /^[0-9]+$/);
assert.equal(JSON.parse(reopened.fork_snapshot('main', 'main', 'original')).ok, false);
assert.equal(JSON.parse(reopened.fork_snapshot('lost', 'preview', 'original')).ok, false);
assert.ok(JSON.parse(reopened.fork_snapshot('restored', 'main', 'original')).ok);
assert.deepEqual(directory().map(b => b.name), ['main', 'preview', 'restored']);
assert.equal(directory()[2].from, 'main');
for (const [branch, expected] of [['restored', 'a'], ['main', 'new']]) {
  assert.ok(JSON.parse(reopened.switch_branch(branch)).ok);
  assert.deepEqual(JSON.parse(reopened.exec('SELECT n FROM t WHERE id = 1')).results[0].rows, [[expected]]);
}
console.log('Named snapshot recovery, persisted directory and source isolation OK');

// Test new Wave 32 WASM API: branch_diff, branch_reset, branch_undo, snapshot_create, branch_from_snapshot.
const api = await import(join(dir, 'pgarbor_wasm.js') + '?wave32');
await api.default({ module_or_path: readFileSync(join(dir, 'pgarbor_wasm_bg.wasm')) });
const wRun = (sql) => JSON.parse(api.exec(sql));
assert.strictEqual(api.current_branch(), 'main');
assert.ok(wRun('CREATE TABLE base_t(id int primary key, v text)').ok);
assert.ok(wRun("INSERT INTO base_t VALUES (1, 'v1')").ok);
assert.strictEqual(JSON.parse(api.snapshot_create('main', 'base_snap')).ok, true);
assert.strictEqual(JSON.parse(api.fork_branch('feat', 'main')).ok, true);
assert.strictEqual(JSON.parse(api.switch_branch('feat')).ok, true);
assert.strictEqual(api.current_branch(), 'feat');
assert.ok(wRun('CREATE TABLE feat_extra(id int primary key)').ok);
assert.ok(wRun('INSERT INTO feat_extra VALUES (42)').ok);

const diffAgainstMain = JSON.parse(api.branch_diff('feat', 'main'));
assert.strictEqual(diffAgainstMain.ok, true);
assert.strictEqual(diffAgainstMain.diff.branch, 'feat');
assert.strictEqual(diffAgainstMain.diff.against, 'main');
assert.match(diffAgainstMain.diff.rendered, /\+ table public\.feat_extra/);
const diffForkPoint = JSON.parse(api.branch_diff('feat', undefined));
assert.strictEqual(diffForkPoint.ok, true);
assert.strictEqual(diffForkPoint.diff.against, null);
assert.match(diffForkPoint.diff.rendered, /\+ table public\.feat_extra/);

// Undo active branch preserves previous head as a backup branch.
assert.ok(wRun('BEGIN').ok);
assert.strictEqual(JSON.parse(api.branch_undo('feat', 'main', 'feat_bak')).error.sqlstate, '25001');
assert.strictEqual(JSON.parse(api.branch_reset('feat', 'main')).error.sqlstate, '25001');
assert.ok(wRun('ROLLBACK').ok);
const undoRes = JSON.parse(api.branch_undo('feat', 'main', 'feat_bak'));
assert.strictEqual(undoRes.ok, true);
assert.strictEqual(undoRes.backup, 'feat_bak');
assert.strictEqual(wRun('SELECT * FROM feat_extra').ok, false);

// Reset active branch back to feat_bak re-attaches session cleanly.
assert.strictEqual(JSON.parse(api.branch_reset('feat', 'feat_bak')).ok, true);
assert.deepStrictEqual(wRun('SELECT id FROM feat_extra').results[0].rows, [['42']]);

// branch_from_snapshot creates an isolated branch from the named snapshot.
assert.strictEqual(JSON.parse(api.branch_from_snapshot('from_snap', 'main', 'base_snap')).ok, true);
assert.strictEqual(JSON.parse(api.switch_branch('from_snap')).ok, true);
assert.strictEqual(api.current_branch(), 'from_snap');
assert.deepStrictEqual(wRun('SELECT v FROM base_t WHERE id = 1').results[0].rows, [['v1']]);
assert.strictEqual(wRun('SELECT * FROM feat_extra').ok, false);

// Verify pgvector starter SQL and binary image export/reopen roundtrip.
assert.ok(wRun('CREATE EXTENSION IF NOT EXISTS vector').ok);
assert.ok(wRun('CREATE TABLE docs(id int primary key, title text, embedding vector(3))').ok);
assert.ok(wRun("INSERT INTO docs VALUES (1, 'a', '[0.95, 0.20, 0.10]'), (2, 'b', '[0.05, 0.15, 0.98]')").ok);
const vecRows = wRun("SELECT id, title, round((embedding <=> '[1.0, 0.1, 0.1]')::numeric, 4) AS d FROM docs ORDER BY embedding <=> '[1.0, 0.1, 0.1]' LIMIT 1");
assert.strictEqual(vecRows.ok, true, vecRows.error?.message);
assert.strictEqual(vecRows.results[0].rows[0][0], '1');

const imageBytes = api.save_image();
assert.ok(imageBytes.length > 0);
const apiReopened = await import(join(dir, 'pgarbor_wasm.js') + '?wave32-reopen');
await apiReopened.default({ module_or_path: readFileSync(join(dir, 'pgarbor_wasm_bg.wasm')) });
const reopenedBranches = apiReopened.open_image(imageBytes);
assert.ok(reopenedBranches.includes('main'));
assert.ok(reopenedBranches.includes('feat'));
assert.ok(reopenedBranches.includes('feat_bak'));
assert.ok(reopenedBranches.includes('from_snap'));
assert.strictEqual(JSON.parse(apiReopened.switch_branch('from_snap')).ok, true);
assert.strictEqual(JSON.parse(apiReopened.exec('SELECT count(*) FROM docs')).results[0].rows[0][0], '2');
console.log('branch_diff, branch_reset, branch_undo, snapshot_create, branch_from_snapshot, pgvector & image roundtrip OK');
