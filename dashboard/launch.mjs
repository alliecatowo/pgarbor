// Evaluated by the CLI. Read the bundled source from stdin, never from the database directory.
import { createHash } from 'node:crypto'
import { homedir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { existsSync, readFileSync } from 'node:fs'
import { mkdir, mkdtemp, rename, rm, writeFile } from 'node:fs/promises'
import { execFileSync } from 'node:child_process'

const output = process.env.PGARBOR_OUTPUT
async function prepare(source) {
  const [major, minor] = process.versions.node.split('.').map(Number)
  if (major < 22 || (major === 22 && minor < 12)) throw Error('Install Node.js 22.12 or newer.')
  const cache = join(homedir(), '.pgarbor', 'dashboard')
  const dest = join(cache, createHash('sha256').update(source).digest('hex'))
  if (existsSync(join(dest, 'dist/app.js'))) return dest
  if (output === 'human') console.error('Building the local dashboard from locked npm packages…')
  await mkdir(cache, { recursive: true, mode: 0o700 })
  const tmp = await mkdtemp(join(cache, 'build-'))
  try {
    for (const [file, text] of Object.entries(JSON.parse(source))) await writeFile(join(tmp, file), text)
    const opts = { cwd: tmp, stdio: 'pipe', timeout: 180000, shell: process.platform === 'win32' }
    execFileSync('npm', ['ci', '--ignore-scripts', '--include=dev', '--prefer-offline', '--no-audit', '--no-fund'], opts)
    execFileSync('npm', ['run', 'build'], opts)
    await rm(join(tmp, 'node_modules'), { recursive: true, force: true })
    try { await rename(tmp, dest) } catch (e) {
      if (!existsSync(join(dest, 'dist/app.js'))) throw e
    }
    return dest
  } finally {
    await rm(tmp, { recursive: true, force: true })
  }
}

try {
  const dest = await prepare(readFileSync(0, 'utf8'))
  const { serve } = await import(pathToFileURL(join(dest, 'server.mjs')))
  const { origin, token, dir, shutdown } = await serve(process.env.PGARBOR_DIR, Number(process.env.PGARBOR_PORT))
  for (const signal of ['SIGTERM','SIGINT','SIGHUP']) process.on(signal, shutdown)
  const url = origin + '/#' + token
  if (output === 'json') console.log(JSON.stringify({ dir, url }))
  else {
    if (output === 'human') console.error('Database directory:', dir, '\nPrivate URL grants write access. Press Ctrl+C to stop.')
    console.log(url)
  }
} catch (e) {
  const used = e.code === 'EADDRINUSE'
  const message = used ? 'address in use' : 'Dashboard startup failed. Check Node.js, npm and directory permissions. ' + e.message
  const exit_code = used ? 2 : 1
  console.error(output === 'json' ? JSON.stringify({error: {
    kind: used ? 'addr_in_use' : 'failure', exit_code, message, sqlstate: null, detail: null, hint: null
  }}) : message)
  process.exitCode = exit_code
}
