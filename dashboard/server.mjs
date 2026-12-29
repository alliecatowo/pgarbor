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

const catalogSql = `SELECT table_schema, table_name, column_name, data_type, is_nullable
FROM information_schema.columns
WHERE table_schema NOT IN ('pg_catalog','information_schema')
ORDER BY table_schema, table_name, ordinal_position`

const tableMetaColumnsSql = `SELECT table_schema, table_name, column_name, data_type, udt_name, is_nullable, column_default, ordinal_position
FROM information_schema.columns
WHERE table_schema NOT IN ('pg_catalog','information_schema')
ORDER BY table_schema, table_name, ordinal_position`

const tableMetaPksSql = `SELECT tc.table_schema, tc.table_name, kcu.column_name, kcu.ordinal_position
FROM information_schema.table_constraints tc
JOIN information_schema.key_column_usage kcu
  ON tc.constraint_name = kcu.constraint_name
 AND tc.table_schema = kcu.table_schema
 AND tc.table_name = kcu.table_name
WHERE tc.constraint_type = 'PRIMARY KEY'
  AND tc.table_schema NOT IN ('pg_catalog','information_schema')
ORDER BY tc.table_schema, tc.table_name, kcu.ordinal_position`

const FILTER_OPS = new Map([
  ['=', '='],
  ['!=', '!='],
  ['<', '<'],
  ['<=', '<='],
  ['>', '>'],
  ['>=', '>='],
  ['LIKE', 'LIKE'],
  ['ILIKE', 'ILIKE'],
  ['IS NULL', 'IS NULL'],
  ['IS NOT NULL', 'IS NOT NULL'],
])

const VECTOR_METRICS = new Map([
  ['l2', { op: '<->', label: 'L2 distance' }],
  ['cosine', { op: '<=>', label: 'Cosine distance' }],
  ['inner', { op: '<#>', label: 'Inner product' }],
])

function requireValue(condition, message) {
  if (!condition) throw new Error(message)
}

export function validFile(name) {
  return typeof name === 'string' && /^[a-zA-Z0-9_][a-zA-Z0-9_. -]*\.pga$/.test(name)
}

export function label(text) {
  requireValue(
    typeof text === 'string' &&
      /^[a-zA-Z0-9_.][a-zA-Z0-9._/-]{0,199}$/.test(text) &&
      !text.split('/').includes('..'),
    'Invalid branch or snapshot name.',
  )
  return text
}

export function quoteIdent(name) {
  requireValue(typeof name === 'string' && name.length > 0 && name.length <= 255 && !name.includes('\0'), 'Invalid SQL identifier.')
  return '"' + name.replaceAll('"', '""') + '"'
}

export function quoteLiteral(value) {
  if (value === null || value === undefined) return 'NULL'
  if (typeof value === 'boolean') return value ? 'true' : 'false'
  if (typeof value === 'number') {
    requireValue(Number.isFinite(value), 'Numeric value must be finite.')
    return String(value)
  }
  const text = String(value)
  requireValue(!text.includes('\0'), 'SQL value cannot contain NUL bytes.')
  return "'" + text.replaceAll("'", "''") + "'"
}

export function clampInt(value, fallback, min, max) {
  const n = Number(value)
  if (!Number.isInteger(n)) return fallback
  return Math.max(min, Math.min(max, n))
}

export function validateVector(raw) {
  let vec = raw
  if (typeof raw === 'string') {
    try {
      vec = JSON.parse(raw)
    } catch {
      throw new Error('Vector must be a valid JSON array of finite numbers.')
    }
  }
  requireValue(Array.isArray(vec) && vec.length > 0 && vec.length <= 4096, 'Vector must be a non-empty array (max 4096 dimensions).')
  const sanitized = vec.map((item, idx) => {
    requireValue(typeof item === 'number' && Number.isFinite(item), `Vector element [${idx}] must be a finite number.`)
    return item
  })
  return '[' + sanitized.join(',') + ']'
}

export function buildFilterClause(columnNames, filter) {
  if (!filter || typeof filter !== 'object') return ''
  const { column, op, value } = filter
  if (!column && !op && (value === undefined || value === '')) return ''
  requireValue(columnNames.has(column), 'Filter column does not exist on this table.')
  const sqlOp = FILTER_OPS.get(String(op || '=').toUpperCase())
  requireValue(Boolean(sqlOp), 'Unsupported filter operator.')
  const col = quoteIdent(column)
  if (sqlOp === 'IS NULL' || sqlOp === 'IS NOT NULL') return ` WHERE ${col} ${sqlOp}`
  requireValue(value !== undefined && value !== null, 'Filter value is required.')
  return ` WHERE ${col} ${sqlOp} ${quoteLiteral(String(value))}`
}

export function buildTableReadSql({ schema, table, columnNames, limit, offset, sortCol, sortDir, filter }) {
  const target = `${quoteIdent(schema)}.${quoteIdent(table)}`
  const where = buildFilterClause(columnNames, filter)
  let order = ''
  if (sortCol) {
    requireValue(columnNames.has(sortCol), 'Sort column does not exist on this table.')
    const dir = String(sortDir || 'ASC').toUpperCase() === 'DESC' ? 'DESC' : 'ASC'
    order = ` ORDER BY ${quoteIdent(sortCol)} ${dir}`
  }
  const lim = clampInt(limit, 50, 1, 200)
  const off = clampInt(offset, 0, 0, 1_000_000)
  return {
    dataSql: `SELECT * FROM ${target}${where}${order} LIMIT ${lim} OFFSET ${off};`,
    countSql: `SELECT count(*) FROM ${target}${where};`,
    limit: lim,
    offset: off,
  }
}

export function buildRowInsertSql({ schema, table, columnNames, values }) {
  requireValue(values && typeof values === 'object' && !Array.isArray(values), 'Row values must be an object.')
  const entries = Object.entries(values).filter(([col]) => columnNames.has(col))
  requireValue(entries.length > 0, 'Provide at least one valid column value to insert.')
  const cols = entries.map(([col]) => quoteIdent(col)).join(', ')
  const vals = entries.map(([, v]) => quoteLiteral(v)).join(', ')
  return `INSERT INTO ${quoteIdent(schema)}.${quoteIdent(table)} (${cols}) VALUES (${vals});`
}

function buildKeyWhere(columnNames, primaryKeys, keyObj) {
  requireValue(keyObj && typeof keyObj === 'object' && !Array.isArray(keyObj), 'Row key is required.')
  const requiredKeys = primaryKeys.length > 0 ? primaryKeys : Object.keys(keyObj)
  requireValue(requiredKeys.length > 0, 'Cannot update or delete without a row identifier.')
  const predicates = requiredKeys.map(col => {
    requireValue(columnNames.has(col), `Key column "${col}" does not exist on this table.`)
    requireValue(Object.prototype.hasOwnProperty.call(keyObj, col), `Missing key value for column "${col}".`)
    const val = keyObj[col]
    return val === null || val === undefined
      ? `${quoteIdent(col)} IS NULL`
      : `${quoteIdent(col)} = ${quoteLiteral(val)}`
  })
  return predicates.join(' AND ')
}

export function buildRowUpdateSql({ schema, table, columnNames, primaryKeys, key, values }) {
  requireValue(values && typeof values === 'object' && !Array.isArray(values), 'Updated values must be an object.')
  const entries = Object.entries(values).filter(([col]) => columnNames.has(col))
  requireValue(entries.length > 0, 'Provide at least one valid column to update.')
  const sets = entries.map(([col, v]) => `${quoteIdent(col)} = ${quoteLiteral(v)}`).join(', ')
  const where = buildKeyWhere(columnNames, primaryKeys, key)
  return `UPDATE ${quoteIdent(schema)}.${quoteIdent(table)} SET ${sets} WHERE ${where};`
}

export function buildRowDeleteSql({ schema, table, columnNames, primaryKeys, key }) {
  const where = buildKeyWhere(columnNames, primaryKeys, key)
  return `DELETE FROM ${quoteIdent(schema)}.${quoteIdent(table)} WHERE ${where};`
}

export function buildVectorSearchSql({ schema, table, columnNames, vectorColumn, metric, queryVector, limit, textColumn, textQuery }) {
  requireValue(columnNames.has(vectorColumn), 'Vector column does not exist on this table.')
  const spec = VECTOR_METRICS.get(String(metric || 'cosine').toLowerCase())
  requireValue(Boolean(spec), 'Unsupported vector distance metric.')
  const vecLit = validateVector(queryVector)
  const qTarget = `${quoteIdent(schema)}.${quoteIdent(table)}`
  const qVecCol = quoteIdent(vectorColumn)
  const lim = clampInt(limit, 10, 1, 200)
  let where = ` WHERE ${qVecCol} IS NOT NULL`
  if (textColumn && textQuery) {
    requireValue(columnNames.has(textColumn), 'Filter text column does not exist on this table.')
    const pattern = '%' + String(textQuery).replaceAll('\\', '\\\\').replaceAll('%', '\\%').replaceAll('_', '\\_') + '%'
    where += ` AND ${quoteIdent(textColumn)}::text ILIKE ${quoteLiteral(pattern)} ESCAPE '\\'`
  }
  const expr = `(${qVecCol} ${spec.op} ${quoteLiteral(vecLit)}::vector)`
  return {
    sql: `SELECT *, ${expr} AS _distance FROM ${qTarget}${where} ORDER BY ${expr} ASC LIMIT ${lim};`,
    metric: String(metric || 'cosine').toLowerCase(),
    op: spec.op,
    limit: lim,
  }
}

export function sanitizeExplainTarget(sql) {
  requireValue(typeof sql === 'string' && sql.trim().length > 0, 'Enter SQL to explain.')
  let trimmed = sql.trim()
  requireValue(!trimmed.startsWith('\\'), 'Enter SQL to explain (meta-commands are not supported).')
  while (trimmed.endsWith(';')) trimmed = trimmed.slice(0, -1).trimEnd()
  requireValue(trimmed.length > 0, 'Enter SQL to explain.')
  requireValue(!trimmed.includes('\0'), 'SQL cannot contain NUL bytes.')
  // Strip existing leading EXPLAIN (...) so users can paste either raw SQL or an EXPLAIN query.
  const stripped = trimmed.replace(/^EXPLAIN\s*(?:\([^)]*\)\s*)?/i, '').trim()
  requireValue(stripped.length > 0, 'Enter SQL to explain.')
  // Block obvious multi-statement smuggling via unquoted semicolons.
  let inSingle = false, inDouble = false
  for (let i = 0; i < stripped.length; i++) {
    const ch = stripped[i]
    if (ch === "'" && !inDouble) {
      if (stripped[i + 1] === "'") { i++; continue }
      inSingle = !inSingle
    } else if (ch === '"' && !inSingle) {
      if (stripped[i + 1] === '"') { i++; continue }
      inDouble = !inDouble
    } else if (ch === ';' && !inSingle && !inDouble) {
      throw new Error('EXPLAIN accepts a single SQL statement at a time.')
    }
  }
  return stripped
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

async function execSql(path, branchName, text) {
  const start = performance.now()
  const report = await command(['exec', path, '-b', label(branchName), '--command-stdin'], text)
  return { statements: report.statements, ms: Math.round(performance.now() - start) }
}

async function execSqlOptional(path, branchName, text) {
  try {
    const res = await execSql(path, branchName, text)
    const stmt = res.statements?.[0] || {}
    return { available: true, columns: stmt.columns || [], rows: stmt.rows || [], ms: res.ms }
  } catch (error) {
    return { available: false, reason: error.message, columns: [], rows: [] }
  }
}

async function loadTableMeta(path, branchName) {
  const colRes = await execSql(path, branchName, tableMetaColumnsSql)
  const pkRes = await execSqlOptional(path, branchName, tableMetaPksSql)
  const pkMap = new Map()
  if (pkRes.available) {
    for (const [schema, table, col] of pkRes.rows) {
      const k = `${schema}\0${table}`
      if (!pkMap.has(k)) pkMap.set(k, [])
      pkMap.get(k).push(col)
    }
  }
  const groups = new Map()
  for (const [schema, table, name, type, udtName, nullable, defVal] of colRes.statements[0]?.rows || []) {
    const k = `${schema}\0${table}`
    if (!groups.has(k)) {
      const pks = pkMap.get(k) || []
      groups.set(k, {
        schema,
        table,
        full_name: `${quoteIdent(schema)}.${quoteIdent(table)}`,
        primary_keys: pks,
        columns: [],
      })
    }
    const entry = groups.get(k)
    entry.columns.push({
      name,
      type,
      udt_name: udtName || type,
      nullable: nullable !== 'NO',
      default: defVal ?? null,
      is_pk: entry.primary_keys.includes(name),
    })
  }
  return [...groups.values()]
}

async function dispatch(dir, payload) {
  const { action, file, branch, name, snapshot, sql } = payload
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
    case 'agent_diff': {
      const args = ['diff', label(branch), '--format', 'agent-trace']
      if (snapshot) args.push('--snapshot', label(snapshot))
      else if (name) args.push('--against', label(name))
      return branchCommand(...args)
    }
    case 'history': {
      try {
        return await command(['history', label(branch), '--db', path])
      } catch (error) {
        return { branch: label(branch), oldest_time: null, oldest_lsn: null, entries: [], error: error.message }
      }
    }
    case 'rewind_preview': {
      const targetSeq = payload.targetSeq !== undefined ? Number(payload.targetSeq) : null
      const targetLsn = typeof payload.targetLsn === 'string' ? payload.targetLsn : null
      const targetSnapshot = payload.snapshot ? label(payload.snapshot) : null
      const branchName = label(branch)
      const hist = await command(['history', branchName, '--db', path])
      const entries = hist.entries || []
      const head = entries.length ? entries[entries.length - 1] : null
      let matched = null
      if (targetSeq !== null && Number.isFinite(targetSeq)) {
        matched = entries.find(e => Number(e.commit_seq) === targetSeq) || null
      } else if (targetLsn) {
        matched = entries.find(e => e.lsn === targetLsn) || null
      }
      const commitsToDiscard = matched && head
        ? entries.filter(e => Number(e.commit_seq) > Number(matched.commit_seq)).length
        : 0
      let diff = null
      if (targetSnapshot) {
        try {
          diff = await branchCommand('diff', branchName, '--snapshot', targetSnapshot, '--format', 'agent-trace')
        } catch (error) {
          diff = { error: error.message }
        }
      }
      const toArg = targetSnapshot
        ? `--to-snapshot ${targetSnapshot}`
        : matched
          ? `--to ${matched.lsn}`
          : ''
      const cliCommand = targetSnapshot
        ? `pgarbor branch reset ${branchName} ${toArg} --yes`
        : matched
          ? `pgarbor rewind ${file} --branch ${branchName} ${toArg} --confirm`
          : null
      return {
        branch: branchName,
        read_only: true,
        head,
        target: matched || (targetSnapshot ? { kind: 'snapshot', label: targetSnapshot } : null),
        commits_to_discard: commitsToDiscard,
        diff,
        cli_command: cliCommand,
      }
    }
    case 'catalog':
    case 'query': {
      const text = action === 'query' ? sql : catalogSql
      requireValue(typeof text === 'string' && text.trim() && !text.trimStart().startsWith('\\'), 'Enter SQL to run.')
      return execSql(path, branch, text)
    }
    case 'table_meta': {
      const tables = await loadTableMeta(path, branch)
      return { tables }
    }
    case 'table_rows': {
      const tables = await loadTableMeta(path, branch)
      const meta = tables.find(t => t.schema === payload.schema && t.table === payload.table)
      requireValue(Boolean(meta), 'Table not found on this branch.')
      const columnNames = new Set(meta.columns.map(c => c.name))
      const { dataSql, countSql, limit, offset } = buildTableReadSql({
        schema: meta.schema,
        table: meta.table,
        columnNames,
        limit: payload.limit,
        offset: payload.offset,
        sortCol: payload.sortCol || '',
        sortDir: payload.sortDir || 'ASC',
        filter: payload.filter || null,
      })
      const dataRes = await execSql(path, branch, dataSql)
      const countRes = await execSqlOptional(path, branch, countSql)
      const total = countRes.available && countRes.rows[0] ? Number(countRes.rows[0][0]) : null
      return {
        meta,
        statement: dataRes.statements[0],
        ms: dataRes.ms,
        limit,
        offset,
        total: Number.isFinite(total) ? total : null,
      }
    }
    case 'row_insert':
    case 'row_update':
    case 'row_delete': {
      requireValue(payload.allowWrite === true, 'Enable Read-Write mode before editing table rows.')
      const tables = await loadTableMeta(path, branch)
      const meta = tables.find(t => t.schema === payload.schema && t.table === payload.table)
      requireValue(Boolean(meta), 'Table not found on this branch.')
      const columnNames = new Set(meta.columns.map(c => c.name))
      let mutationSql
      if (action === 'row_insert') {
        mutationSql = buildRowInsertSql({ schema: meta.schema, table: meta.table, columnNames, values: payload.values })
      } else if (action === 'row_update') {
        mutationSql = buildRowUpdateSql({
          schema: meta.schema, table: meta.table, columnNames,
          primaryKeys: meta.primary_keys, key: payload.key, values: payload.values,
        })
      } else {
        mutationSql = buildRowDeleteSql({
          schema: meta.schema, table: meta.table, columnNames,
          primaryKeys: meta.primary_keys, key: payload.key,
        })
      }
      const res = await execSql(path, branch, mutationSql)
      return { statement: res.statements[0], ms: res.ms, sql: mutationSql }
    }
    case 'explain': {
      const targetSql = sanitizeExplainTarget(sql)
      const analyze = Boolean(payload.analyze)
      const options = analyze ? 'ANALYZE, BUFFERS, FORMAT JSON' : 'FORMAT JSON'
      const explainSql = `EXPLAIN (${options}) ${targetSql};`
      const res = await execSql(path, branch, explainSql)
      const stmt = res.statements[0]
      let plan = null
      const cell = stmt?.rows?.[0]?.[0]
      if (cell !== undefined && cell !== null) {
        plan = typeof cell === 'string' ? JSON.parse(cell) : cell
      }
      return { sql: explainSql, analyze, plan, raw: stmt, ms: res.ms }
    }
    case 'vector_search': {
      const tables = await loadTableMeta(path, branch)
      const meta = tables.find(t => t.schema === payload.schema && t.table === payload.table)
      requireValue(Boolean(meta), 'Table not found on this branch.')
      const columnNames = new Set(meta.columns.map(c => c.name))
      const built = buildVectorSearchSql({
        schema: meta.schema,
        table: meta.table,
        columnNames,
        vectorColumn: payload.vectorColumn,
        metric: payload.metric,
        queryVector: payload.queryVector,
        limit: payload.limit,
        textColumn: payload.textColumn || '',
        textQuery: payload.textQuery || '',
      })
      const res = await execSql(path, branch, built.sql)
      return { statement: res.statements[0], sql: built.sql, metric: built.metric, op: built.op, ms: res.ms }
    }
    case 'inspector': {
      const branchName = label(branch)
      // Run sequentially so CLI file locks never collide on the same .pga file.
      const slowQueries = await execSqlOptional(
        path,
        branchName,
        `SELECT query, calls, total_exec_time, mean_exec_time, rows, shared_blks_hit, shared_blks_read FROM pg_catalog.pg_stat_statements ORDER BY total_exec_time DESC LIMIT 25`,
      )
      const extensions = await execSqlOptional(
        path,
        branchName,
        `SELECT e.extname, e.extversion, n.nspname AS schema, e.extrelocatable FROM pg_catalog.pg_extension e LEFT JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace ORDER BY e.extname`,
      )
      const roles = await execSqlOptional(
        path,
        branchName,
        `SELECT rolname, rolsuper, rolinherit, rolcreaterole, rolcreatedb, rolcanlogin, rolconnlimit FROM pg_catalog.pg_roles ORDER BY rolname`,
      )
      const settings = await execSqlOptional(
        path,
        branchName,
        `SELECT name, setting, unit, category, short_desc, source FROM pg_catalog.pg_settings ORDER BY name`,
      )
      return { slowQueries, extensions, roles, settings }
    }
    case 'storage': {
      let statusReport = null
      let inspectReport = null
      let statusError = null
      let inspectError = null
      try { statusReport = await command(['status', path]) } catch (e) { statusError = e.message }
      try { inspectReport = await command(['inspect', path, '--space']) } catch (e) { inspectError = e.message }
      return { status: statusReport, inspect: inspectReport, statusError, inspectError }
    }
    case 'compact': {
      requireValue(payload.confirm === true, 'Confirm compaction before rewriting the database file.')
      return command(['compact', path])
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
      for await (const chunk of req) chunks.push(chunk)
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
  console.log('PGArbor · Studio\nDatabase directory:', dir, '\nOpen this private URL (grants write access):\n' + origin + '/#' + token)
}
