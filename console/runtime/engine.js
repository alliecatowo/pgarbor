import init, {branch_directory, create_snapshot, fork_snapshot, open_image, save_image, exec, fork_branch, switch_branch, transaction_status} from './demo/pkg/pgarbor_wasm.js'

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

self.onmessage = async ({data}) => {
  try {
    if (data.image) {
      await init()
      const branches = open_image(new Uint8Array(data.image))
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
      await init()
      check(exec(seed))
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
    const schema = txn === 'I' ? JSON.parse(exec(catalog)).results?.[0]?.rows : undefined
    postMessage({active, results, ms, txn, schema, directory: txn === "I" ? directory() : undefined})
  } catch (error) {
    const fatal = Boolean(data.start || data.image || error instanceof WebAssembly.RuntimeError)
    const message = typeof error === 'string' ? error : [error.sqlstate,error.message,error.hint].filter(Boolean).join(' · ')
    postMessage({active, error:message || 'Database operation failed', fatal,
      txn: fatal ? undefined : transaction_status()})
  }
}
