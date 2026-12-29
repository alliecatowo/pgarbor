import React, { useState, useEffect, useRef } from 'react'
import { createRoot } from 'react-dom/client'
import { EditorView, basicSetup } from 'codemirror'
import { keymap } from '@codemirror/view'
import { Prec } from '@codemirror/state'
import { sql, PostgreSQL } from '@codemirror/lang-sql'
import { HighlightStyle, syntaxHighlighting } from '@codemirror/language'
import { tags } from '@lezer/highlight'
import { oneDarkTheme } from '@codemirror/theme-one-dark'
import {
  ArrowRight, Camera, Check, ChevronDown, Database, Download, Folder, GitBranch,
  GitCompare, HardDrive, History, Layers, LayoutDashboard, Play, Plus,
  RefreshCw, Search, SquareTerminal, Table2, X,
} from 'lucide-react'
import './style.css'

const token = location.hash.slice(1) || sessionStorage.getItem('key')
if (token) sessionStorage.setItem('key', token)
history.replaceState(null, '', '/')

async function api(action, data) {
  const response = await fetch('/api', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ' + token },
    body: JSON.stringify({ action, ...data }),
  })
  const result = await response.json()
  if (!response.ok) throw new Error(result.error)
  return result
}

const quote = value => '"' + value.replaceAll('"', '""') + '"'
const bytes = n => n < 1024 ** 2 ? (n / 1024).toFixed(1) + ' KiB' : (n / 1024 ** 2).toFixed(1) + ' MiB'
const pages = { Overview: LayoutDashboard, Branches: GitBranch, Tables: Table2, 'SQL editor': SquareTerminal }
const sample = `CREATE TABLE seedlings (
  id int PRIMARY KEY,
  species text,
  height_cm int
);
INSERT INTO seedlings VALUES
  (1, 'Silver birch', 32),
  (2, 'Coast redwood', 58),
  (3, 'White oak', 26);

SELECT * FROM seedlings ORDER BY height_cm DESC;`

function Logo() {
  return <div className="brand"><svg width="28" height="30" viewBox="0 0 30 32" aria-hidden="true">
    <path d="M7 27V5M7 20c0-9 15-4 15-15" stroke="currentColor" strokeWidth="3" fill="none"/>
    {[ [7,5], [22,5], [7,27] ].map(([x,y]) => <circle key={x+'-'+y} cx={x} cy={y} r="4" fill="currentColor"/>)}
  </svg>PGArbor</div>
}

function Select({ label, options, value, onChange }) {
  return <label className="select"><select aria-label={label} value={value} onChange={e => onChange(e.target.value)}>
    {options.map(option => <option key={option} value={option}>{option}</option>)}
  </select><ChevronDown size={14}/></label>
}

function Dialog({ action, branch, onClose, onSave, busy, error }) {
  const ref = useRef()
  useEffect(() => { ref.current.showModal() }, [])
  const create = action === 'create'
  const noun = create ? 'database' : action === 'fork' ? 'branch' : 'snapshot'
  return <dialog ref={ref} onCancel={e => { e.preventDefault(); if (!busy) onClose() }}>
    <form onSubmit={e => { e.preventDefault(); onSave(Object.fromEntries(new FormData(e.target))) }}>
      <div className="row"><h2>New {noun}</h2><button type="button" aria-label="Close" disabled={busy} onClick={onClose}><X/></button></div>
      <label>Name<input autoFocus name="name" required maxLength={120} placeholder={create ? 'orchard' : action === 'fork' ? 'feature/reviews' : 'before-migration'}/></label>
      {create ? <p>A single .pga file in the local directory.</p> : <p>Source branch · <code>{branch.name}</code></p>}
      {action === 'fork' && branch.snapshots.length > 0 && <label>Starting point<select name="snapshot">
        <option value="">Current head</option>
        {branch.snapshots.map(x => <option key={x}>{x}</option>)}
      </select></label>}
      {error && <p role="alert">{error}</p>}
      <button disabled={busy} className="primary">Create {noun}</button>
    </form>
  </dialog>
}

function App() {
  const [workspace, setWorkspace] = useState({ files: [], dir: '' })
  const [file, setFile] = useState('')
  const [info, setInfo] = useState(null)
  const [branchName, setBranchName] = useState('')
  const [page, setPage] = useState('Overview')
  const [dialog, setDialog] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [revision, setRevision] = useState(0)
  const [drafts, setDrafts] = useState(new Map())
  const [runs, setRuns] = useState([])
  const branch = info?.branches.find(b => b.name === branchName)
  const key = JSON.stringify([file, branch?.id])
  const draft = drafts.get(key) ?? 'SELECT 42 AS answer;'
  const save = text => setDrafts(prev => new Map(prev).set(key, text))
  const context = { file, branch: branchName }

  async function work(fn) {
    setBusy(true)
    setError('')
    try { await fn() }
    catch (e) { setError(e.message) }
    finally { setBusy(false) }
  }

  async function refresh(current = file, target = branchName) {
    const workspace = await api('files')
    setWorkspace(workspace)
    if (!workspace.files.includes(current)) {
      current = workspace.files[0] || ''
      target = ''
    }
    setFile(current)
    setInfo(null)
    if (!current) return
    const overview = await api('overview', { file: current })
    setInfo(overview)
    setBranchName(overview.branches.find(b => b.name === target)?.name ||
      overview.branches.find(b => b.is_default)?.name || overview.branches[0]?.name || '')
    setRevision(r => r + 1)
  }
  useEffect(() => { work(() => refresh()) }, [])

  function create({ name, snapshot }) {
    work(async () => {
      const creating = dialog === 'create'
      const next = creating ? name.replace(/\.pga$/, '') + '.pga' : file
      await api(dialog, { ...context, file: next, name, snapshot })
      setDialog('')
      if (creating) setPage('Overview')
      await refresh(next, creating ? '' : dialog === 'fork' ? name : branchName)
    })
  }

  function navigate(page) {
    setPage(page)
    setError('')
  }
  function switchBranch(name) {
    setBranchName(name)
    setError('')
  }
  function edit(text) {
    save(text)
    navigate('SQL editor')
  }
  const open = action => { setError(''); setDialog(action) }

  return <div className="shell">
    <aside>
      <Logo/>
      <fieldset disabled={busy}>
        <div className="row section">Databases<button aria-label="New database" title="New database" className="plain" onClick={() => open('create')}><Plus/></button></div>
        <div className="files">{workspace.files.map(f => <button key={f} className={file === f ? 'chosen' : ''} onClick={() => work(async () => { navigate('Overview'); await refresh(f, '') })}>
          <Database/><span>{f}</span>{f === file && <Check/>}
        </button>)}</div>
        <div className="section">Workspace</div>
        <nav>{Object.entries(pages).map(([name, Icon]) => <button key={name} disabled={!branch} aria-current={page === name ? 'page' : undefined} onClick={() => navigate(name)}>
          <Icon/>{name}
        </button>)}</nav>
      </fieldset>
      <footer><div><i/> Local console</div><small>Pre-alpha · Disposable data only</small></footer>
    </aside>
    <main>
      <fieldset disabled={busy} className="top">
        <Database/><strong>{file || 'Databases'}</strong>
        {branch && <><span>/</span><GitBranch/><Select label="Current branch" value={branchName} options={info.branches.map(b => b.name)} onChange={switchBranch}/></>}
        <button className="plain" aria-label="Refresh" title="Refresh" onClick={() => work(() => refresh())}><RefreshCw className={busy ? 'spin' : ''}/></button>
      </fieldset>
      <div className="content">
        {error && !dialog && <div role="alert">{error}</div>}
        {!branch && !busy && <section className="welcome">
          <div className="motif"><GitBranch/></div>
          <h1>{file ? 'Database unavailable' : 'Start with a local file'}</h1>
          <p>{file ? 'Select another file or refresh after closing other connections.' : 'Create a database or add a .pga file to this directory and refresh.'}</p>
          <code>{workspace.dir}</code>
          <button className="primary" onClick={() => open('create')}><Plus/>New database</button>
        </section>}
        {branch && <fieldset disabled={busy}>
          <div className="row heading"><h1>{page}</h1>
            <div className="actions">
              {page === 'Branches' && <button onClick={() => open('snapshot')}><Camera/>Snapshot</button>}
              <button className={page === 'Branches' || page === 'Overview' ? 'primary' : ''} onClick={() => open('fork')}><GitBranch/>New branch</button>
            </div>
          </div>
          {page === 'Overview' && <>
            <div className="path"><Folder/>{workspace.dir}</div>
            <div className="stats">{[
              [HardDrive,'File size',bytes(info.bytes)], [GitBranch,'Branches',info.branches.length],
              [Camera,'Snapshots',info.branches.reduce((n, b) => n + b.snapshots.length, 0)]
            ].map(([Icon, label, value]) => <div key={label}><span><Icon/>{label}</span><strong>{value}</strong></div>)}</div>
            <section className="hero">
              <div className="section"><i/> Current branch</div>
              <h2>{branch.name}</h2>
              <p>Head #{branch.head_seq} · {branch.parent ? 'From ' + branch.parent : 'Root branch'}</p>
              <div className="actions">
                <button onClick={() => navigate('SQL editor')}><SquareTerminal/>Open SQL editor</button>
                <button onClick={() => navigate('Tables')}><Table2/>Browse tables</button>
              </div>
              <svg viewBox="0 0 320 160" aria-hidden="true">
                <path d="M0 116H310 M30 116C160 116 80 41 200 41H310 M120 86C155 35 176 83 230 83H310"/>
                {[[56,116],[128,116],[200,116],[272,116],[214,41],[272,41],[272,83]].map(([cx,cy]) =>
                  <circle key={cx+'-'+cy} cx={cx} cy={cy} r="6"/>)}
              </svg>
            </section>
          </>}
          {['Overview','Branches'].includes(page) && <>
            <div className="row"><h2>{page === 'Overview' ? 'Branches' : 'Select a branch'}</h2>
              {page === 'Overview' && <button className="plain" onClick={() => navigate('Branches')}>Manage<ArrowRight/></button>}
            </div>
            <section className="scroll"><table>
              <thead><tr><th>Name</th><th>Parent</th><th>Head</th><th>Snapshots</th><th>Updated</th></tr></thead>
              <tbody>{info.branches.map(b => <tr key={b.id}>
                <td><button className={'plain ' + (b.id === branch.id ? 'active' : '')} onClick={() => switchBranch(b.name)}><GitBranch/>{b.name}{b.is_default && <small>Default</small>}</button></td>
                <td>{b.parent ?? '—'}</td><td>#{b.head_seq}</td><td>{b.snapshots.length}</td>
                <td>{new Date(b.updated_unix_ms).toLocaleString()}</td>
              </tr>)}</tbody>
            </table></section>
          </>}
          {page === 'Branches' && <Branches key={key+revision} {...{branch, context, info, work}}/>}
          {page === 'Tables' && <Tables key={key+revision} {...{context, work, edit}}/>}
          {page === 'SQL editor' && <Editor key={key} {...{context, draft, save, busy, work}}
            history={runs.filter(run => run.key === key)} record={run => setRuns(prev => [{...run,key}, ...prev].slice(0, 30))}
            sync={async () => setInfo(await api('overview', {file}))}/>}
        </fieldset>}
      </div>
    </main>
    {dialog && <Dialog action={dialog} branch={branch} onClose={() => setDialog('')} onSave={create} busy={busy} error={error}/>}
  </div>
}

function Branches({ branch, info, context, work }) {
  const others = info.branches.filter(b => b.id !== branch.id).map(b => b.name)
  const [name, setName] = useState(others.includes(branch.parent) ? branch.parent : others[0])
  const [diff, setDiff] = useState(null)
  return <>
    <h2>Snapshots · {branch.name}</h2>
    <section className="pad">
      {branch.snapshots.map(label => <code className="pill" key={label}><Camera/>{label}</code>)}
      <p>{branch.snapshots.length ? 'Choose a snapshot as the starting point when creating a new branch.' : 'Take a snapshot to keep this version as a future starting point.'}</p>
    </section>
    <h2>Schema changes</h2>
    <section className="pad">
      {!others.length ? <p>Create a second branch to compare schemas.</p> : <>
        <div className="actions"><code>{branch.name}</code> compared with
          <Select label="Compare with" options={others} value={name} onChange={n => { setName(n); setDiff(null) }}/>
          <button onClick={() => work(async () => { setDiff(null); setDiff(await api('diff', {...context,name})) })}><GitCompare/>Compare</button>
        </div>
        {diff && (diff.schema.length ? diff.schema.map((change,i) => <div className="change" key={i}>
          <small>{change.kind}</small> {change.object_type} <code>{change.name}</code>
          {change.details.length > 0 && <pre>{JSON.stringify(change.details,null,2)}</pre>}
        </div>) : <p>No schema differences reported.</p>)}
      </>}
    </section>
  </>
}

function display(value) {
  return typeof value === 'string' ? value : JSON.stringify(value)
}

function Grid({ result }) {
  const [filter, setFilter] = useState('')
  const [start, setStart] = useState(0)
  const rows = result.rows.filter(row => !filter || row.some(v => display(v).toLowerCase().includes(filter.toLowerCase())))
  const visible = rows.slice(start, start + 100)
  function download() {
    const blob = new Blob([JSON.stringify({ columns: result.columns, rows }, null, 2)], { type: 'application/json' })
    const link = document.createElement('a')
    link.href = URL.createObjectURL(blob)
    link.download = 'results.json'
    link.click()
    setTimeout(() => URL.revokeObjectURL(link.href), 1000)
  }
  return <>
    <div className="row tools">
      <label className="search"><Search/><input type="search" placeholder="Filter displayed rows" aria-label="Filter displayed rows" value={filter} onChange={e => { setStart(0); setFilter(e.target.value) }}/></label>
      <button className="plain" onClick={download}><Download/>JSON ({rows.length})</button>
    </div>
    <div className="scroll"><table className="data">
      <thead><tr>{result.columns.map((c,i) => <th key={i}>{c.name}</th>)}</tr></thead>
      <tbody>{visible.map((row,i) => <tr key={i}>{row.map((v,j) => <td key={j}>{v === null ? <em>NULL</em> : display(v)}</td>)}</tr>)}</tbody>
    </table></div>
    {rows.length > 100 && <div className="row tools">
      <button disabled={!start} onClick={() => setStart(start - 100)}>Previous</button>
      {start+1}–{start+visible.length} of {rows.length}
      <button disabled={start+100 >= rows.length} onClick={() => setStart(start + 100)}>Next</button>
    </div>}
    {!rows.length && <p className="pad">No rows to display.</p>}
  </>
}

function Tables({ context, work, edit }) {
  const [tables, setTables] = useState(null)
  const [selected, setSelected] = useState('')
  const [result, setResult] = useState(null)
  const [offset, setOffset] = useState(0)
  const [order, setOrder] = useState('')
  const query = (table, skip, sort) => `SELECT * FROM ${table}${sort ? ' ORDER BY '+sort : ''} LIMIT 100 OFFSET ${skip};`
  async function load(table, skip = 0, sort = '') {
    setSelected(table)
    setOffset(skip)
    setOrder(sort)
    setResult(null)
    const response = await api('query', { ...context, sql: query(table, skip, sort) })
    setResult(response.statements[0])
  }
  useEffect(() => { work(async () => {
    const response = await api('catalog', context)
    const groups = new Map()
    for (const [schema, table, column, type, nullable] of response.statements[0].rows) {
      const name = quote(schema)+'.'+quote(table)
      if (!groups.has(name)) groups.set(name, [])
      groups.get(name).push({ column, type, nullable })
    }
    setTables(groups)
    if (groups.size) await load(groups.keys().next().value)
  }) }, [])

  if (!tables) return <p>Reading schema…</p>
  if (!tables.size) return <section className="pad"><h2>Empty schema</h2>
    <p>Open a sample script in the editor to create your first table.</p>
    <button onClick={() => edit(sample)}><SquareTerminal/>Review sample SQL</button>
  </section>
  return <>
    <div className="row tools">
      <Select label="Table" value={selected} options={[...tables.keys()]} onChange={name => work(() => load(name))}/>
      <button onClick={() => edit(query(selected, offset, order))}><SquareTerminal/>Edit query</button>
    </div>
    <details><summary>Columns ({tables.get(selected).length})</summary>
      {tables.get(selected).map(({column,type,nullable}) => <div key={column} className="change"><code>{column}</code> {type} {nullable === 'NO' && 'NOT NULL'}</div>)}
    </details>
    {result && <section>
      <Grid key={selected+offset+order} result={result}/>
      <div className="row tools">
        <div className="actions">Sort <Select label="Sort rows" value={order || 'Unsorted'}
          options={['Unsorted', ...tables.get(selected).flatMap(({column}) => [quote(column)+' ASC',quote(column)+' DESC'])]}
          onChange={sort => work(() => load(selected, 0, sort === 'Unsorted' ? '' : sort))}/></div>
        <div className="actions">
          <button disabled={!offset} onClick={() => work(() => load(selected, offset-100, order))}>Previous</button>
          Page {offset/100+1}
          <button disabled={result.rows.length < 100} onClick={() => work(() => load(selected, offset+100, order))}>Next</button>
        </div>
      </div>
    </section>}
  </>
}

const colors = syntaxHighlighting(HighlightStyle.define([
  { tag: tags.keyword, color: '#83ebaf' },
  { tag: tags.name, color: '#e8edef' },
  { tag: tags.comment, color: '#8c99ab' },
  { tag: [tags.string,tags.number,tags.bool], color: '#f3c979' },
  { tag: [tags.typeName,tags.operator], color: '#b4b8fa' },
  { tag: tags.invalid, color: '#ffbdb2' },
]))

function Editor({ context, draft, save, busy, work, history, record, sync }) {
  const parent = useRef()
  const editor = useRef()
  const execute = useRef()
  const [result, setResult] = useState(null)
  const [showHistory, setShowHistory] = useState(false)
  function replace(text) {
    const view = editor.current
    view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text } })
    setShowHistory(false)
    view.focus()
  }
  execute.current = () => {
    if (busy) return
    const { state } = editor.current
    const { from, to } = state.selection.main
    const sql = from === to ? state.doc.toString() : state.sliceDoc(from, to)
    setResult(null)
    setShowHistory(false)
    work(async () => {
      const report = await api('query', { ...context, sql })
      setResult(report)
      record({ sql, ms: report.ms })
      await sync()
    })
  }
  useEffect(() => {
    const view = new EditorView({
      parent: parent.current,
      doc: draft,
      extensions: [
        Prec.highest(keymap.of([{ key: 'Mod-Enter', run: () => { execute.current(); return true } }])),
        basicSetup, sql({ dialect: PostgreSQL }), oneDarkTheme, colors, EditorView.lineWrapping,
        EditorView.contentAttributes.of({ 'aria-label': 'SQL' }),
        EditorView.updateListener.of(update => { if (update.docChanged) save(update.state.doc.toString()) }),
      ],
    })
    editor.current = view
    return () => view.destroy()
  }, [])

  return <>
    <section className="editor">
      <div className="row tools">
        <button className="plain" onClick={() => replace(sample)}>Load sample</button>
        <button className="plain" onClick={() => setShowHistory(!showHistory)}><History/>History ({history.length})</button>
      </div>
      {showHistory && <div className="history">
        {history.map(({sql,ms}, i) => <button key={i} onClick={() => replace(sql)}><span>{sql}</span>{ms} ms</button>)}
        {!history.length && <p>No successful queries on this branch in this tab.</p>}
      </div>}
      <div ref={parent}/>
      <div className="row tools"><span>Runs selection or script · Writes persist to <code>{context.branch}</code></span>
        <button className="primary" onClick={() => execute.current()}><Play/>Run SQL <kbd>{/Mac/.test(navigator.platform) ? '⌘' : 'Ctrl'} ↵</kbd></button>
      </div>
    </section>
    <div className="row"><h2>Results</h2>{result && <code>{result.ms} ms</code>}</div>
    {!result && <section className="pad">{busy ? 'Running…' : 'Run a query to see results.'}</section>}
    {result?.statements.map(s => <section key={s.index}>
      <div className="tag"><Check/>{s.tag || 'Completed'}</div>
      {s.notices.map((notice,i) => <pre key={i}>{notice}</pre>)}
      {s.earlier?.map((r,i) => <Grid key={i} result={r}/>)}
      {s.rows && <Grid result={s}/>}
      {s.copy_data && <pre>{s.copy_data}</pre>}
    </section>)}
  </>
}

createRoot(document.getElementById('root')).render(<App/>)
