import { createServer } from 'node:http'
import { randomBytes } from 'node:crypto'
import { execFile } from 'node:child_process'
import { promisify } from 'node:util'
import { access, constants, lstat, mkdir, readFile, readdir, realpath, stat } from 'node:fs/promises'
import { join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const home = import.meta.dirname
const cli = resolve(process.env.PGARBOR_BIN || join(home, '../target/debug/pgarbor'))
const run = promisify(execFile)
const catalog = `SELECT table_schema, table_name, column_name, data_type, is_nullable
FROM information_schema.columns
WHERE table_schema NOT IN ('pg_catalog','information_schema')
ORDER BY table_schema, table_name, ordinal_position`

function requireValue(condition, message) {
  if (!condition) throw new Error(message)
}

function validFile(name) {
  return typeof name === 'string' && /^[a-zA-Z0-9_][a-zA-Z0-9_. -]*\.pga$/.test(name)
}

function label(text) {
  requireValue(typeof text === 'string' && /^[a-zA-Z0-9_.][a-zA-Z0-9._/-]{0,199}$/.test(text), 'Invalid branch or snapshot name.')
  return text
}

function parse(raw) {
  // Don't silently round large PostgreSQL integers in the browser.
  return JSON.parse(raw, (_, value, context) =>
    Number.isInteger(value) && !Number.isSafeInteger(value) ? context.source : value)
}

async function command(args, input = '') {
  let result
  try {
    const pending = run(cli, ['--json', ...args], { timeout: 30000, maxBuffer: 8 * 1024 * 1024 })
    // A child that rejects its flags can close the pipe before reading. Its exit
    // report is authoritative, including when stdin has already been closed.
    pending.child.stdin?.on('error', () => {})
    pending.child.stdin?.end(input)
    result = await pending
  } catch (error) {
    if (error.killed || error.code === 'ERR_CHILD_PROCESS_STDIO_MAXBUFFER') {
      throw new Error('CLI time or output limit reached. Check for committed changes before retrying.')
    }
    result = error
  }
  let report
  try {
    report = parse(result.stdout || result.stderr)
  } catch {
    throw new Error('PGArbor returned no readable report. Check the CLI build and file lock.')
  }
  const problem = report.error || report.statements?.find(s => s.error)?.error
  if (problem) throw new Error([problem.sqlstate, problem.message, problem.detail, problem.hint].filter(Boolean).join(' · '))
  return report
}

async function dispatch(dir, { action, file, branch, name, snapshot, sql }) {
  if (action === 'files') {
    const files = (await readdir(dir, { withFileTypes: true }))
      .filter(entry => entry.isFile() && validFile(entry.name)).map(entry => entry.name).sort()
    return { dir, files }
  }
  requireValue(validFile(file), 'Use a local .pga filename.')
  const path = join(dir, file)
  if (action === 'create') return command(['init', path])
  const info = await lstat(path)
  requireValue(info.isFile() && info.nlink === 1, 'Choose a regular, unlinked database file.')
  const branchCommand = (...args) => command(['branch', ...args, '--db', path])
  switch (action) {
    case 'overview': {
      const { branches } = await branchCommand('list')
      return { branches, bytes: (await stat(path)).size }
    }
    case 'fork':
      return branchCommand('create', label(name), '--from', label(branch),
        ...(snapshot ? ['--snapshot', label(snapshot)] : []))
    case 'snapshot':
      return branchCommand('snapshot', 'create', label(branch), label(name))
    case 'diff':
      return branchCommand('diff', label(branch), '--against', label(name))
    case 'catalog':
    case 'query': {
      const text = action === 'query' ? sql : catalog
      requireValue(typeof text === 'string' && text.trim() && !text.trimStart().startsWith('\\'), 'Enter SQL to run.')
      const start = performance.now()
      const report = await command(['exec', path, '-b', label(branch), '--command-stdin'], text)
      return { statements: report.statements, ms: Math.round(performance.now() - start) }
    }
    default: throw new Error('Unknown operation.')
  }
}

const assets = {
  '/': ['index.html', 'text/html; charset=utf-8'],
  '/app.js': ['dist/app.js', 'text/javascript; charset=utf-8'],
  '/app.css': ['dist/app.css', 'text/css; charset=utf-8'],
}

export async function serve(folder, port = 0) {
  await access(cli, constants.X_OK)
  await mkdir(folder, { recursive: true, mode: 0o700 })
  const dir = await realpath(folder)
  const token = randomBytes(32).toString('hex')
  let busy = false, stopping = false
  let host, origin
  const server = createServer(async (req, res) => {
    res.setHeader('Cache-Control', 'no-store')
    res.setHeader('Content-Security-Policy', "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; object-src 'none'")
    res.setHeader('Referrer-Policy', 'no-referrer')
    res.setHeader('X-Content-Type-Options', 'nosniff')
    const fail = (status, error) => {
      res.writeHead(status, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ error }))
    }
    if (!host || req.headers.host !== host) return fail(403, 'Use the URL in your terminal.')
    if (req.method === 'GET') {
      const asset = /^\/[\w.-]+\.woff2$/.test(req.url) ? ['dist' + req.url, 'font/woff2'] : assets[req.url]
      if (!asset) return fail(404, 'Not found.')
      try {
        const body = await readFile(join(home, asset[0]))
        res.writeHead(200, { 'Content-Type': asset[1] })
        res.end(body)
      } catch {
        fail(404, 'Missing asset. Run npm run build.')
      }
      return
    }
    if (req.method !== 'POST' || req.url !== '/api' || req.headers.origin !== origin ||
        req.headers.authorization !== 'Bearer ' + token || req.headers['content-type'] !== 'application/json') {
      return fail(403, 'Reopen the private URL in your terminal.')
    }
    if (!(Number(req.headers['content-length']) <= 65536) || req.headers['transfer-encoding']) {
      return fail(413, 'Request exceeds 64 KiB.')
    }
    const chunks = []
    try {
      try {
      for await (const chunk of req) chunks.push(chunk)
    } catch { return }
    if (stopping) return fail(503, 'Console is shutting down.')
    } catch {
      if (!res.destroyed) fail(400, 'Incomplete request.')
      return
    }
    if (busy) return fail(409, 'Another operation is running. Try again shortly.')
    busy = true
    try {
      const data = await dispatch(dir, JSON.parse(Buffer.concat(chunks)))
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(data))
    } catch (error) {
      fail(400, error.message)
    } finally {
      busy = false
    }
  })
  await new Promise((done, reject) => server.once('error', reject).listen(port, '127.0.0.1', done))
  host = '127.0.0.1:' + server.address().port
  origin = 'http://' + host
  const shutdown = () => {
    if (stopping) return
    stopping = true
    server.close()
    // Incomplete requests must not hold the process open forever. The running
    // execFile keeps Node alive until it completes or reaches its own timeout.
    const deadline = setTimeout(() => server.closeAllConnections(), 32000)
    deadline.unref()
  }
  return { server, origin, token, dir, shutdown }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { origin, token, dir, shutdown } = await serve(process.env.PGARBOR_DIR || join(home, 'data'), Number(process.env.PORT || 0))
  for (const signal of ['SIGTERM','SIGINT','SIGHUP']) process.on(signal, shutdown)
  console.log('PGArbor · Local console\nDatabase directory:', dir, '\nOpen this private URL (grants write access):\n' + origin + '/#' + token)
}
