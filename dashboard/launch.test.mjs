import { test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { join, resolve } from 'node:path'
import { tmpdir } from 'node:os'
import { createInterface } from 'node:readline'

test('installed CLI starts outside the checkout and shuts down on SIGTERM', {timeout: 180000}, async t => {
  const dir = await mkdtemp(join(tmpdir(), 'arbor cli-'))
  const bin = resolve(process.env.PGARBOR_BIN || 'target/debug/pgarbor')
  const child = spawn(bin, ['dashboard', 'start', '--dir', dir, '--port', '0', '--json'], {cwd: dir})
  t.after(async () => {
    child.kill()
    await rm(dir, {recursive:true, force:true})
  })
  let errors = ''
  child.stderr.on('data', chunk => { errors += chunk })
  const lines = createInterface({input: child.stdout})
  const [line] = await Promise.race([once(lines, 'line'), once(child, 'exit').then(() => { throw Error(errors) })])
  const { url } = JSON.parse(line)
  const { origin, hash } = new URL(url)
  assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/)
  assert.equal((await fetch(origin + '/app.js')).status, 200)
  const response = await fetch(origin + '/api', {method:'POST',
    headers:{origin, authorization:'Bearer ' + hash.slice(1), 'Content-Type':'application/json'},
    body:JSON.stringify({action:'create',file:'sample.pga'})})
  assert.equal(response.status, 200)
  // Observe the file lock before signalling the parent, so shutdown races
  // with a real active write rather than an idle server.
  const pending = fetch(origin + '/api', {method:'POST',
    headers:{origin, authorization:'Bearer ' + hash.slice(1), 'Content-Type':'application/json'},
    body:JSON.stringify({action:'query',file:'sample.pga',branch:'main',
      sql:'SELECT pg_sleep(1); CREATE TABLE drained(id int)'})})
  let locked = false
  for (let i = 0; i < 50 && !locked; i++) {
    await new Promise(resolve => setTimeout(resolve, 10))
    locked = spawnSync(bin, ['status','sample.pga'], {cwd:dir}).status === 4
  }
  assert.ok(locked)
  const done = once(child, 'exit')
  child.kill('SIGTERM')
  assert.equal((await pending).status, 200)
  assert.equal((await done)[0], 0)
  assert.equal(spawnSync(bin, ['exec','sample.pga','-c','SELECT * FROM drained'], {cwd:dir}).status, 0)
  await assert.rejects(fetch(origin))
})
