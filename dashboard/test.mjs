import { test } from 'node:test'
import assert from 'node:assert/strict'
import { mkdtemp, rm, symlink } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { serve } from './server.mjs'

async function fixture(t) {
  const dir = await mkdtemp(join(tmpdir(), 'pgarbor-dashboard-'))
  const { server, origin, token } = await serve(dir)
  t.after(async () => {
    server.close()
    await rm(dir, { recursive: true, force: true })
  })
  const call = async (action, data = {}, headers = {}, status = 200) => {
    const response = await fetch(origin + '/api', {
      method: 'POST',
      headers: { origin, 'Content-Type': 'application/json', authorization: 'Bearer ' + token, ...headers },
      body: JSON.stringify({ action, file: 'test.pga', branch: 'main', ...data }),
    })
    const result = await response.json()
    assert.equal(response.status, status, JSON.stringify(result))
    return result
  }
  return { call, dir, origin }
}

test('UI assets, private local API, file selection and exclusive create', async t => {
  const { call, dir, origin } = await fixture(t)
  for (const path of ['/', '/app.css', '/app.js']) {
    const response = await fetch(origin + path)
    assert.equal(response.status, 200)
    await response.body.cancel()
  }
  await call('files', {}, { origin: 'https://example.org' }, 403)
  await call('files', {}, { authorization: '' }, 403)
  await call('create', { file: '../invalid.pga' }, {}, 400)
  assert.deepEqual((await call('files')).files, [])
  await call('create')
  await call('create', {}, {}, 400)
  await symlink(join(dir, 'test.pga'), join(dir, 'linked.pga'))
  assert.deepEqual((await call('files')).files, ['test.pga'])
  await call('overview', { file: 'linked.pga' }, {}, 400)
  assert.equal((await fetch(origin + '/test.pga')).status, 404)
})

test('CLI round trip, fork from a snapshot, branch isolation and schema diff', async t => {
  const { call } = await fixture(t)
  await call('create')
  const run = async (sql, branch = 'main') => (await call('query', { sql, branch })).statements.at(-1)
  await run('CREATE TABLE records (id bigint, note text); INSERT INTO records VALUES (9223372036854775807, NULL)')
  await call('snapshot', { name: 'start' })
  await run("INSERT INTO records VALUES (1, 'after')")
  await call('fork', { name: 'feature/test', snapshot: 'start' })
  assert.deepEqual((await run('SELECT * FROM records', 'feature/test')).rows, [['9223372036854775807', null]])
  assert.deepEqual((await run('SELECT count(*) FROM records')).rows, [[2]])
  await run('CREATE TABLE notes (id int)', 'feature/test')
  const overview = await call('overview')
  assert.ok(overview.bytes > 0)
  assert.equal(overview.branches.find(b => b.name === 'feature/test').parent, 'main')
  assert.deepEqual(overview.branches.find(b => b.name === 'main').snapshots, ['start'])
  const { schema } = await call('diff', { branch: 'feature/test', name: 'main' })
  assert.equal(schema[0].name, 'public.notes')
  assert.equal(schema[0].kind, 'added')
  const { statements } = await call('catalog')
  assert.deepEqual(statements[0].rows.map(row => row.slice(0,3)), [['public','records','id'], ['public','records','note']])
  const error = await call('query', { sql: 'SELECT * FROM notes' }, {}, 400)
  assert.match(error.error, /42P01/)
})

test('large dashboard queries stream as one implicit transaction', async t => {
  const { call } = await fixture(t)
  await call('create')
  const sql = '/*' + 'x'.repeat(40960) + '*/ SELECT 7 AS value'
  assert.deepEqual((await call('query', { sql })).statements[0].rows, [[7]])
  await call('query', { sql: 'CREATE TABLE demo (id int)' })
  await call('query', { sql: 'INSERT INTO demo VALUES (1); SELECT 1/0' }, {}, 400)
  assert.deepEqual((await call('query', { sql: 'SELECT count(*) FROM demo' })).statements[0].rows, [[0]])
})
