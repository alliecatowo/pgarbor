const el = id => document.getElementById(id)
const examples = [
`SELECT a.name AS artist, s.name AS stage,
       sh.starts_at, sh.price
FROM shows sh
JOIN artists a ON a.id = sh.artist_id
JOIN stages s ON s.id = sh.stage_id
ORDER BY sh.starts_at;`,
`UPDATE shows SET price = price + 5
WHERE stage_id = 1
RETURNING id, starts_at, price;`,
`SELECT s.name, SUM(t.tickets) AS tickets,
       SUM(sh.price * t.tickets) AS projected_sales
FROM sales t JOIN shows sh ON t.show_id = sh.id
JOIN stages s ON s.id = sh.stage_id
GROUP BY s.name ORDER BY projected_sales DESC;`,
`SELECT a.name, SUM(t.tickets) AS sold,
       RANK() OVER (ORDER BY SUM(t.tickets) DESC) AS rank
FROM artists a JOIN shows sh ON a.id = sh.artist_id
JOIN sales t ON t.show_id = sh.id
GROUP BY a.name ORDER BY sold DESC;`,
`BEGIN;
DELETE FROM sales;
SELECT count(*) FROM sales;
ROLLBACK;
SELECT count(*) FROM sales;`, ''
]
const status = el('status'), output = el('output'), branch = el('branch')
let worker, editor, timer, active, request, results, catalog, busy
const parents = new Map(), history = []
function add(parent, tag, text) {
  const item = document.createElement(tag)
  item.textContent = text
  parent.append(item)
  return item
}
function lock(value) {
  busy = value
  for (const item of document.querySelectorAll('.console button, .console select')) item.disabled = value
  el('reset').disabled = false
  el('export').disabled = value || !results?.length
  el('diff').disabled = value || !el('relation').value || !el('against').value
}
function load(text) {
  editor.set(text)
  editor.schema(catalog)
}
function fail(message) {
  clearTimeout(timer)
  worker?.terminate()
  lock(true)
  status.textContent = message + ' Reset to restart.'
}
function send(data) {
  request = data
  lock(true)
  output.replaceChildren()
  status.textContent = data.start ? 'Loading festival database…' : 'Running…'
  timer = setTimeout(() => fail('Time limit reached.'), data.start ? 60000 : 15000)
  worker.postMessage(data)
}
function run() {
  if (busy) return
  const sql = editor.query().trim()
  if (sql) send({sql})
}
function choose(name) {
  if (name !== active) send({branch:name})
}
function renderBranches() {
  const against = el('against')
  const previous = against.value
  branch.replaceChildren()
  against.replaceChildren()
  el('lineage').replaceChildren()
  for (const [name, parent] of parents) {
    branch.add(new Option(name, name))
    if (name !== active) against.add(new Option(name, name))
    const button = add(el('lineage'), 'button', name)
    button.setAttribute('aria-pressed', name === active)
    if (parent) add(button, 'small', '↳ from ' + parent)
    button.onclick = () => choose(name)
  }
  branch.value = active
  if (parents.has(previous) && previous !== active) against.value = previous
}
function renderSchema(rows) {
  const names = [...new Set(rows.map(r => r[0]))]
  catalog = Object.fromEntries(names.map(name => [name,rows.filter(r => r[0] === name).map(r => r[1])]))
  editor.schema(catalog)
  const relation = el('relation')
  const previous = relation.value || 'shows'
  relation.replaceChildren()
  el('tables').replaceChildren()
  for (const name of names) {
    relation.add(new Option(name, name))
    const group = add(el('tables'), 'details', '')
    add(group, 'summary', name)
    for (const [table,column,type] of rows) {
      if (table === name) add(group,'small',column + ' · ' + type)
    }
    add(group, 'button', 'Browse rows →').onclick = () => {
      relation.value = name
      load('SELECT * FROM public."' + name.replaceAll('"','""') + '" LIMIT 100;')
      run()
    }
  }
  if (names.includes(previous)) relation.value = previous
}
function render({data}) {
  clearTimeout(timer)
  if (data.fatal) return fail(data.error)
  const source = active
  active = data.active
  if (!parents.has(active)) parents.set(active, source)
  renderBranches()
  results = data.results
  if (data.schema) renderSchema(data.schema)
  else if (source !== active) renderSchema([])
  lock(false)
  if (data.error) {
    status.textContent = 'Error · ' + active
    add(output,'p',data.error)
    return
  }
  if (request.sql && !request.start) {
    history.unshift({branch:active, sql:request.sql})
    history.length = Math.min(history.length, 30)
    el('history').length = 1
    for (const h of history) el('history').add(new Option(h.branch + ' · ' + h.sql.slice(0,48)))
  }
  const state = {T:' · In transaction', E:' · Rollback required'}[data.txn] || ''
  const label = request.compare ? request.table + ' · ' + request.compare + ' → ' : ''
  status.textContent = label + active + ' · ' + data.ms + ' ms' + state
  if (!results.length) add(output,'p','Connected to ' + active + '. Run SQL or compare a table.')
  for (const result of results) {
    add(output,'small',result.tag + (result.total > result.rows.length ? ' · first 100 shown' : ''))
    if (!result.columns.length) continue
    const table = add(output,'table','')
    const head = table.createTHead().insertRow()
    for (const col of result.columns) add(head,'th',col.name)
    const body = table.createTBody()
    for (const row of result.rows) {
      const tr = body.insertRow()
      if (request.compare) tr.className = row[0].startsWith('+') ? 'added' : 'removed'
      for (const cell of row) add(tr,'td',cell ?? 'NULL')
    }
  }
}
async function restart() {
  clearTimeout(timer)
  worker?.terminate()
  active = 'main'
  parents.clear()
  parents.set('main', null)
  history.length = 0
  el('history').length = 1
  el('sample').selectedIndex = 0
  renderBranches()
  lock(true)
  el('reset').disabled = true
  try {
    if (!editor) {
      const module = await import('./editor.js')
      editor = module.editor(el('sql'), examples[0], run)
    }
    renderSchema([])
    load(examples[0])
    worker = new Worker(new URL('./engine.js', import.meta.url), {type:'module'})
    worker.onerror = () => fail('Engine unavailable.')
    worker.onmessage = render
    send({start:true, fork:'preview', sql:examples[0]})
  } catch (error) { fail(error.message) }
}
branch.onchange = () => choose(branch.value)
el('run').onclick = run
el('sample').onchange = e => {
  load(examples[e.target.selectedIndex - 1])
  e.target.selectedIndex = 0
}
el('history').onchange = e => {
  if (e.target.selectedIndex) load(history[e.target.selectedIndex - 1].sql)
  e.target.selectedIndex = 0
}
el('export').onclick = () => {
  const a = document.createElement('a')
  a.href = URL.createObjectURL(new Blob([JSON.stringify(results,null,2)], {type:'application/json'}))
  a.download = 'festival-results.json'
  a.click()
  setTimeout(() => URL.revokeObjectURL(a.href), 1000)
}
el('fork').onclick = () => {
  el('parent').textContent = active
  el('name').value = ''
  el('dialog').showModal()
}
el('cancel').onclick = () => el('dialog').close()
el('create').onsubmit = event => {
  event.preventDefault()
  el('dialog').close()
  send({fork:el('name').value})
}
el('diff').onclick = () => send({compare:el('against').value, table:el('relation').value})
el('reset').onclick = () => { if (confirm('Discard all branches, queries and history?')) restart() }
lock(true)
el('reset').disabled = true
const observer = new IntersectionObserver(entries => {
  if (entries.some(entry => entry.isIntersecting)) {
    observer.disconnect()
    restart()
  }
})
observer.observe(el('playground'))
