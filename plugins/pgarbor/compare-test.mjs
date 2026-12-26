// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { compareRows } from './compare.mjs';

export function checkComparisons(db, cli) {
  const edit = (branch, sql) => cli('exec', db, '--branch', branch, '-c', sql);
  edit(
    'main',
    `CREATE TABLE stock (id bigint, zone text, units bigint, note text);
    INSERT INTO stock VALUES (9007199254740992,'east',9007199254740992,NULL),
    (9007199254740993,'east',4,'no change'),(1,'west',2,'old'),(1,'east',3,'old');
    CREATE TABLE bad_key(id int,n text); INSERT INTO bad_key VALUES (NULL,'test');
    CREATE TABLE bulk(id int,n int); INSERT INTO bulk SELECT i,i FROM generate_series(1,501) i;
    CREATE TABLE prices(id int, amount int);`,
  );
  cli('branch', 'create', 'review', '--from', 'main', '--db', db);
  edit(
    'review',
    `UPDATE stock SET units=9007199254740993,note='null' WHERE id=9007199254740992;
    DELETE FROM stock WHERE id=1; INSERT INTO stock VALUES (2,'north',5,'new'),(3,'north',5,'new');
    DROP TABLE prices; CREATE TABLE prices(id int,amount text);`,
  );
  edit('main', 'CREATE TABLE only_on_base (id int)');
  const heads = () => cli('--json', 'branch', 'list', '--db', db).toString();
  const before = heads();
  const args = {
    base: 'main',
    branch: 'review',
    table: 'stock',
    keys: ['id', 'zone'],
    columns: ['units', 'note'],
  };
  const requests = [
    {},
    { examples: 1 },
    { examples: 2, branch: 'main', base: 'review' },
    { keys: ['id'] },
    { keys: ['id'], table: 'bad_key', columns: ['n'] },
    { keys: ['id'], table: 'bulk', columns: ['n'] },
    { table: 'prices', keys: ['id'], columns: ['amount'] },
    { examples: 11 },
    { examples: -1 },
    { examples: '1' },
    { table: 'stock" WHERE 1=1 --' },
    { columns: ['id'] },
    { keys: [] },
    { keys: ['id', 'id'] },
    { keys: ['id', null] },
    { keys: ['id', 'zone', 'one', 'two', 'three'] },
    { branch: 'main' },
    { base: '--help' },
    { db: 'elsewhere' },
    { table: 'public.stock' },
    { columns: ['n', 'n'] },
    { columns: ['id;DELETE FROM stock'] },
    { branch: 'missing' },
  ].map((extra) => ({ name: 'compare_rows', arguments: { ...args, ...extra } }));
  requests.push(
    { name: 'schema_diff', arguments: { branch: 'review', base: 'main' } },
    { name: 'schema_diff', arguments: { branch: 'review' } },
  );
  const input =
    requests
      .map((params, id) => JSON.stringify({ jsonrpc: '2.0', id, method: 'tools/call', params }))
      .join('\n') + '\n';
  const output = execFileSync(
    process.execPath,
    [fileURLToPath(new URL('server.mjs', import.meta.url))],
    { input, encoding: 'utf8', env: { ...process.env, PGARBOR_AGENT_DB: db } },
  )
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line).result);
  assert.equal(output.length, requests.length);
  for (const i of [0, 1, 2, output.length - 1, output.length - 2])
    assert.ok(!output[i].isError, output[i].content[0].text);
  const result = (i) => JSON.parse(output[i].content[0].text);
  assert.deepEqual(result(0).counts, { added: 2, removed: 2, changed: 1, unchanged: 1 });
  assert.equal(result(0).beforeRows, 4);
  assert.equal(result(0).afterRows, 4);
  assert.ok(!('samples' in result(0)));
  assert.ok(!output[0].content[0].text.includes('9007199254740992'));
  assert.deepEqual(result(1).samples.changed, [
    {
      key: ['9007199254740992', 'east'],
      before: ['9007199254740992', null],
      after: ['9007199254740993', 'null'],
    },
  ]);
  assert.equal(result(1).samples.added.length, 1);
  assert.equal(result(1).samples.removed.length, 1);
  assert.equal(result(2).samples.added.length, 2);
  assert.deepEqual(result(2).samples.changed[0].after, result(1).samples.changed[0].before);
  assert.match(output[3].content[0].text, /unique/);
  assert.match(output[4].content[0].text, /non-null/);
  assert.match(output[5].content[0].text, /500 rows/);
  assert.match(output[6].content[0].text, /types differ/);
  for (const [i, r] of output.entries())
    if (i >= 3 && i < output.length - 2) assert.equal(r.isError, true, 'comparison ' + i);
  assert.match(output.at(-2).content[0].text, /only_on_base/);
  assert.doesNotMatch(output.at(-1).content[0].text, /only_on_base/);
  assert.equal(heads(), before);
  let checks = 0;
  assert.throws(
    () =>
      compareRows(args, (command, input) => {
        const raw = execFileSync(
          process.env.PGARBOR_BIN || 'pgarbor',
          ['--json', ...command, '--db', db],
          { input, encoding: 'utf8' },
        );
        if (command[0] === 'branch' && ++checks === 2) {
          const changed = JSON.parse(raw);
          changed.branches.find((b) => b.name === 'review').head_seq++;
          return JSON.stringify(changed);
        }
        return raw;
      }),
    /heads changed/,
  );
  console.log(
    'MCP branch comparison, exact integers, composite keys, limits, schema drift and changing heads passed',
  );
}
