import init, {version, branch_directory, create_snapshot, fork_snapshot, open_image, save_image, exec, exec_params, fork_branch, switch_branch, transaction_status} from './demo/pkg/pgarbor_wasm.js'

// Chrome can fail a large WASM cache write when a second tab opens.
// Retry only module loading. Never repeat a database operation.
async function startEngine(port) {
  if (port) {
    const compiled = await new Promise(resolve => {
      port.onmessage = event => resolve(event.data)
      port.onmessageerror = () => resolve(null)
    })
    port.close()
    if (compiled) {
      try {
        await init({module_or_path: compiled})
        return
      } catch (error) {
        // A new deployment may have changed the bindings since page load.
        if (!(error instanceof WebAssembly.LinkError)) throw error
      }
    }
  }
  try {
    await init()
  } catch (error) {
    if (error instanceof WebAssembly.RuntimeError) throw error
    const url = new URL('./demo/pkg/pgarbor_wasm_bg.wasm', import.meta.url)
    const response = await fetch(url, {cache: 'no-store'})
    if (!response.ok) throw error
    await init({module_or_path: await response.arrayBuffer()})
  }
}

const seed = `CREATE TABLE artists (id int PRIMARY KEY, name text, genre text);
INSERT INTO artists VALUES (1,'Velvet Circuit','House'),(2,'Sunset Atlas','Indie'),
 (3,'Late Checkout','Disco'),(4,'Cloud Study','Ambient'),(5,'Saffron Sky','Soul'),(6,'Cobalt Club','Techno');
CREATE TABLE stages (id int PRIMARY KEY, name text, capacity int);
INSERT INTO stages VALUES (1,'Canopy',1200),(2,'Lakefront',650),(3,'Glasshouse',400);
CREATE TABLE shows (id int PRIMARY KEY, artist_id int REFERENCES artists(id),
 stage_id int REFERENCES stages(id), starts_at timestamp, price int);
INSERT INTO shows VALUES
 (1,4,3,'2026-08-15 16:30',20),(2,2,1,'2026-08-15 17:00',35),
 (3,5,2,'2026-08-15 18:30',30),(4,3,3,'2026-08-15 20:00',28),
 (5,1,1,'2026-08-15 21:00',45),(6,6,2,'2026-08-15 23:00',40);
CREATE TABLE sales (id int PRIMARY KEY, show_id int REFERENCES shows(id), channel text, tickets int);
INSERT INTO sales VALUES (1,1,'web',185),(2,1,'box office',42),(3,2,'web',720),
 (4,3,'web',480),(5,4,'web',310),(6,5,'web',940),(7,6,'web',530),
 (8,5,'box office',115),(9,3,'box office',90),(10,6,'box office',103);`
const catalog = `SELECT table_name, column_name, data_type FROM information_schema.columns
WHERE table_schema = 'public' ORDER BY table_name, ordinal_position`
let active = 'main'
const directory = () => JSON.parse(branch_directory())

function check(json) {
  const response = JSON.parse(json)
  if (!response.ok) throw response.error
  return response.results
}

function connect(name) {
  check(switch_branch(name))
  active = name
}

// Migration and recovery workers ask for definitions. Compare clean sessions so
// script-local search paths and formatting settings cannot change the diff.
function inspectSchema() {
  connect(active)
  const [columns, constraints, indexes] = check(exec(`
SELECT c.relname, a.attname, pg_catalog.format_type(a.atttypid,a.atttypmod), a.attnotnull, pg_catalog.pg_get_expr(d.adbin,d.adrelid), a.attidentity, a.attgenerated
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid=a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid=c.oid AND d.adnum=a.attnum
WHERE n.nspname='public' AND c.relkind IN ('r','p','v','m','f') AND a.attnum>0 AND NOT a.attisdropped
ORDER BY c.relname, a.attnum;
SELECT c.relname,k.conname,pg_catalog.pg_get_constraintdef(k.oid)
FROM pg_catalog.pg_constraint k
JOIN pg_catalog.pg_class c ON c.oid=k.conrelid
JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
WHERE n.nspname='public' AND k.contype <> 'n'
ORDER BY c.relname,k.conname;
SELECT tablename,indexname,indexdef FROM pg_catalog.pg_indexes
WHERE schemaname='public' ORDER BY tablename,indexname`))
  return {columns: columns.rows, constraints: constraints.rows, indexes: indexes.rows, version: version()}
}

function snapshot(table) {
  const quoted = '"' + table.replaceAll('"','""') + '"'
  const [result] = check(exec('SELECT * FROM public.' + quoted + ' LIMIT 501'))
  if (result.rows.length > 500) throw Error('Compare supports tables with up to 500 rows.')
  return result
}

// Multiset difference preserves duplicates and ignores storage order.
function minus(left, right) {
  const counts = new Map()
  for (const row of right) {
    const key = JSON.stringify(row)
    counts.set(key, (counts.get(key) || 0) + 1)
  }
  return left.filter(row => {
    const key = JSON.stringify(row)
    if (!counts.get(key)) return true
    counts.set(key, counts.get(key) - 1)
    return false
  })
}

// Only disposable comparison workers hold row values. Never send them in
// inspection messages, and release the baseline before adopting the worker.
let baseline
function inventory() {
  const [tables] = check(exec(`SELECT c.relname
FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
WHERE n.nspname='public' AND c.relkind='r' ORDER BY c.relname LIMIT 33`))
  if (tables.rows.length > 32) return null
  const entries = new Map()
  let remaining = 2000
  for (const [name] of tables.rows) {
    const from = ' FROM ONLY public."' + name.replaceAll('"','""') + '"'
    const [count] = check(exec('SELECT count(*)' + from))
    const size = Number(count.rows[0][0])
    if (!Number.isSafeInteger(size) || size < 0) throw Error('Could not count table rows.')
    const entry = {size}
    if (size <= Math.min(remaining, 500)) {
      const [result] = check(exec('SELECT *' + from + ' LIMIT 501'))
      if (result.rows.length !== size) throw Error('Row count changed during inspection.')
      entry.result = result
      remaining -= size
    }
    entries.set(name, entry)
  }
  return entries
}

function rowImpact(phase) {
  if (phase === 'before') {
    baseline = inventory()
    return
  }
  const before = baseline
  baseline = undefined
  if (before === undefined) throw Error('Missing row comparison baseline.')
  const after = before && inventory()
  if (!after) return {state:'limit'}
  const tables = []
  for (const table of new Set([...before.keys(), ...after.keys()])) {
    const left = before.get(table)
    const right = after.get(table)
    const item = {table, before:left?.size ?? null, after:right?.size ?? null}
    if (!left || !right) {
      item.removed = left?.size ?? 0
      item.added = right?.size ?? 0
    } else if (left.result && right.result &&
      JSON.stringify(left.result.columns) === JSON.stringify(right.result.columns)) {
      item.removed = minus(left.result.rows, right.result.rows).length
      item.added = minus(right.result.rows, left.result.rows).length
    }
    tables.push(item)
  }
  return {state:'compared', tables}
}

function compare(table, reference) {
  const current = active
  const after = snapshot(table)
  let before
  connect(reference)
  try { before = snapshot(table) } finally { connect(current) }
  if (JSON.stringify(before.columns) !== JSON.stringify(after.columns)) {
    throw Error('Column names or types differ. Compare tables with matching schemas.')
  }
  const removed = minus(before.rows, after.rows)
  const added = minus(after.rows, before.rows)
  return [{columns:[{name:'Branch'}, ...after.columns],
    rows:[...removed.map(r => ['− ' + reference,...r]), ...added.map(r => ['+ ' + current,...r])],
    tag: removed.length || added.length ? removed.length + ' removed · ' + added.length + ' added' : 'Identical rows'}]
}

// Run only inside a disposable copy of the destination. All names must
// resolve exactly before quoting them. Row values never become SQL text.
function recoverRows({table, columns, rows, fork}) {
  if (fork) {
    if (!/^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(fork)) throw Error('Choose a valid new branch name.')
    check(fork_branch(fork, active))
    connect(fork)
  }
  const available = check(exec_params(`SELECT a.attname
    FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid=a.attrelid
    JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
    WHERE n.nspname='public' AND c.relkind='r' AND c.relname=$1
    AND a.attnum>0 AND NOT a.attisdropped AND a.attgenerated=''`, [table]))[0].rows
  const names = new Set(available.map(row => row[0]))
  if (!names.size || !columns.length || columns.some(name => !names.has(name)) ||
      new Set(columns).size !== columns.length) throw Error('Choose an ordinary public table with matching writable columns. Use unique column aliases.')
  if (!rows.length || rows.length * columns.length > 128 || rows.some(row => row.length !== columns.length))
    throw Error('Choose up to 128 cells per insert.')
  const quote = name => '"' + name.replaceAll('"','""') + '"'
  const fields = columns.map(quote).join(', ')
  let index = 0
  const values = rows.map(row => '(' + row.map(() => '$' + (++index)).join(', ') + ')').join(', ')
  const sql = 'INSERT INTO public.' + quote(table) + ' (' + fields + ') VALUES ' + values + ' RETURNING ' + fields
  const [result] = check(exec_params(sql, rows.flat()))
  if (transaction_status() !== 'I' || JSON.stringify(result.rows) !== JSON.stringify(rows))
    throw Error('Returned values differ from the selection. Check types, defaults and triggers.')
  const image = save_image()
  if (image.byteLength > 1048576) throw Error('The result exceeds the 1 MiB project limit.')
  postMessage({image:image.buffer, active, sql, result}, [image.buffer])
}

// Only used in a disposable copy. The UI adopts this worker after verification.
function importCsv({table, columns, rows, branch}) {
  const valid = name => /^[a-z][a-z0-9_]{0,62}$/.test(name)
  if (!valid(table) || !columns.length || columns.length > 32 || !columns.every(valid) ||
      new Set(columns).size !== columns.length || !rows.length || rows.length > 1000 ||
      rows.some(row => row.length !== columns.length) || !/^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,31}$/.test(branch))
    throw Error('Invalid CSV import settings.')
  const then = performance.now()
  check(fork_branch(branch, active))
  connect(branch)
  const target = 'public."' + table + '"'
  check(exec('CREATE TABLE ' + target + ' (' + columns.map(c => '"' + c + '" text').join(', ') + ')'))
  const size = Math.floor(128 / columns.length)
  for (let offset = 0; offset < rows.length; offset += size) {
    const batch = rows.slice(offset, offset + size)
    let index = 0
    const values = batch.map(row => '(' + row.map(() => '$' + (++index)).join(', ') + ')').join(', ')
    const [result] = check(exec_params('INSERT INTO ' + target + ' VALUES ' + values + ' RETURNING *', batch.flat()))
    if (JSON.stringify(result.rows) !== JSON.stringify(batch)) throw Error('Imported values did not match the CSV.')
  }
  if (transaction_status() !== 'I' || save_image().byteLength > 16 * 1024 * 1024)
    throw Error('Could not save the import within the 16 MiB workspace limit.')
  const sql = 'SELECT * FROM ' + target + ' LIMIT 100;'
  const results = check(exec(sql))
  results[0].total = results[0].rows.length
  const schema = check(exec(catalog))[0].rows
  postMessage({directory:directory(), active, schema, results, sql, imported:rows.length, ms:(performance.now()-then).toFixed(1)})
}

self.onmessage = async ({data}) => {
  try {
    // API reference runs in a new worker for each batch, without a project image.
    if (data.reference) {
      await startEngine(data.modulePort)
      const raw = data.params === undefined ? exec(data.sql) : exec_params(data.sql, data.params)
      if (raw.length > 262144) throw Error('Result too large. Add a LIMIT.')
      const results = check(raw)
      if (results.length > 16) throw Error('Use at most 16 statements.')
      if (transaction_status() !== 'I') throw Error('Finish the transaction within the request.')
      for (const result of results) {
        result.total = result.rows.length
        result.rows = result.rows.slice(0, 100)
      }
      postMessage({results})
      return
    }
    if (data.image) {
      await startEngine(data.modulePort)
      const branches = open_image(new Uint8Array(data.image))
      if (data.branch && data.branch !== active) connect(data.branch)
      if (data.csv) return importCsv(data.csv)
      if (data.compareSnapshot) {
        // Only a disposable worker receives this request. Never export its image or rows.
        const { label, sequence } = data.compareSnapshot
        const source = directory().find(b => b.name === active)
        if (!source?.snapshots.some(p => p.label === label && p.sequence === sequence))
          throw Error('Snapshot no longer matches this branch.')
        const before = inspectSchema()
        rowImpact('before')
        const temporary = 'inspect-' + crypto.randomUUID()
        check(fork_snapshot(temporary, active, label))
        connect(temporary)
        const after = inspectSchema()
        after.impact = rowImpact('after')
        postMessage({before, after})
        return
      }
      if (data.recover) return recoverRows(data.recover)
      if (data.historyPort) {
        // Each file needs its own WASM instance. Exchange bounded row data
        // directly between disposable workers, never through the UI thread.
        const port = data.historyPort
        const inspection = inspectSchema()
        if (data.head) {
          port.postMessage(inventory())
        } else {
          baseline = await new Promise((resolve, reject) => {
            port.onmessage = event => resolve(event.data)
            port.onmessageerror = () => reject(Error('Could not compare saves.'))
          })
          inspection.impact = rowImpact('after')
        }
        port.close()
        postMessage({directory:directory(), active, inspection})
        return
      }
      const schema = check(exec(catalog))[0].rows
      postMessage({branches, directory: directory(), schema, active, txn: transaction_status()})
      return
    }
    if (data.save) {
      const image = save_image()
      postMessage({image: image.buffer}, [image.buffer])
      return
    }
    if (data.start) {
      await startEngine(data.modulePort)
      if (!data.blank) check(exec(data.template?.seed ?? seed))
    }
    if ((data.snapshot || data.fork || data.branch || data.compare) && transaction_status() !== 'I') {
      throw Error('Commit or roll back before changing or comparing branches.')
    }
    const then = performance.now()
    if (data.snapshot) check(create_snapshot(active, data.snapshot))
    if (data.restore) check(fork_snapshot(data.fork, data.restore.branch, data.restore.label))
    else if (data.fork) check(fork_branch(data.fork, active))
    if (data.fork || data.branch) connect(data.fork || data.branch)
    const results = data.compare ? compare(data.table, data.compare) : data.sql ? check(exec(data.sql)) : []
    const ms = (performance.now() - then).toFixed(1)
    for (const result of results) {
      result.total = result.rows.length
      result.rows = result.rows.slice(0, data.compare ? 1000 : 100)
    }
    const txn = transaction_status()
    // Avoid changing the outcome of a user's open transaction with a metadata query.
    const inspection = data.inspect && txn === 'I' ? inspectSchema() : undefined
    if (inspection && data.rowPhase) inspection.impact = rowImpact(data.rowPhase)
    const schema = txn === 'I' ? JSON.parse(exec(catalog)).results?.[0]?.rows : undefined
    postMessage({active, results, ms, txn, schema, inspection, directory: txn === "I" ? directory() : undefined})
  } catch (error) {
    const fatal = Boolean(data.start || data.image || error instanceof WebAssembly.RuntimeError)
    const message = typeof error === 'string' ? error : [error.sqlstate,error.message,error.hint].filter(Boolean).join(' · ')
    postMessage({active, error:message || 'Database operation failed', fatal,
      txn: fatal ? undefined : transaction_status()})
  }
}
