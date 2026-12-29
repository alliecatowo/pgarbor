import React, { useState, useEffect, useRef, useMemo } from 'react'
import { createRoot } from 'react-dom/client'
import { EditorView, basicSetup } from 'codemirror'
import { keymap } from '@codemirror/view'
import { Prec } from '@codemirror/state'
import { sql, PostgreSQL } from '@codemirror/lang-sql'
import { HighlightStyle, syntaxHighlighting } from '@codemirror/language'
import { tags } from '@lezer/highlight'
import { oneDarkTheme } from '@codemirror/theme-one-dark'
import {
  Activity, AlertTriangle, ArrowRight, Camera, Check, ChevronDown, Clock,
  Compass, Database, Download, Flame, Folder, Gauge, GitBranch,
  GitCompare, HardDrive, History, Info, Layers, LayoutDashboard, Lock,
  Package, Pencil, Play, Plus, RefreshCw, RotateCcw, Save, Search, Settings,
  Shield, SquareTerminal, Table2, Trash2, Unlock, Users, X,
} from 'lucide-react'
import './style.css'

const token = location.hash.slice(1) || sessionStorage.getItem('key')
if (token) sessionStorage.setItem('key', token)
history.replaceState(null, '', '/')

async function api(action, data = {}) {
  const response = await fetch('/api', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ' + token },
    body: JSON.stringify({ action, ...data }),
  })
  const result = await response.json()
  if (!response.ok) throw new Error(result.error)
  return result
}

const quote = value => '"' + String(value).replaceAll('"', '""') + '"'
const fmtBytes = n => {
  const num = Number(n || 0)
  if (num < 1024) return num + ' B'
  if (num < 1024 ** 2) return (num / 1024).toFixed(1) + ' KiB'
  if (num < 1024 ** 3) return (num / 1024 ** 2).toFixed(1) + ' MiB'
  return (num / 1024 ** 3).toFixed(2) + ' GiB'
}
const fmtMs = n => Number.isFinite(Number(n)) ? Number(n).toFixed(2) + ' ms' : '—'

const pages = {
  Overview: LayoutDashboard,
  Branches: GitBranch,
  Tables: Table2,
  'SQL editor': SquareTerminal,
  Explain: Flame,
  Vectors: Compass,
  Inspector: Gauge,
}

const sample = `CREATE TABLE seedlings (
  id int PRIMARY KEY,
  species text NOT NULL,
  height_cm int
);
INSERT INTO seedlings VALUES
  (1, 'Silver birch', 32),
  (2, 'Coast redwood', 58),
  (3, 'White oak', 26);

SELECT * FROM seedlings ORDER BY height_cm DESC;`

const vectorSample = `CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE documents (
  id int PRIMARY KEY,
  title text NOT NULL,
  embedding vector(3)
);
INSERT INTO documents VALUES
  (1, 'PGArbor overview', '[0.9, 0.1, 0.2]'),
  (2, 'Branching internals', '[0.8, 0.3, 0.1]'),
  (3, 'Time travel guide', '[0.1, 0.9, 0.4]');`

function display(value) {
  if (value === null || value === undefined) return ''
  return typeof value === 'string' ? value : JSON.stringify(value)
}

function Logo() {
  return <div className="brand"><svg width="28" height="30" viewBox="0 0 30 32" aria-hidden="true">
    <path d="M7 27V5M7 20c0-9 15-4 15-15" stroke="currentColor" strokeWidth="3" fill="none"/>
    {[[7,5],[22,5],[7,27]].map(([x,y]) => <circle key={x+'-'+y} cx={x} cy={y} r="4" fill="currentColor"/>)}
  </svg>PGArbor<small>Studio</small></div>
}

function Select({ label, options, value, onChange }) {
  return <label className="select"><select aria-label={label} value={value} onChange={e => onChange(e.target.value)}>
    {options.map(option => {
      const val = typeof option === 'string' ? option : option.value
      const text = typeof option === 'string' ? option : option.label
      return <option key={val} value={val}>{text}</option>
    })}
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
  const [explainDraft, setExplainDraft] = useState('SELECT 1;')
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
    const ws = await api('files')
    setWorkspace(ws)
    if (!ws.files.includes(current)) {
      current = ws.files[0] || ''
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

  function navigate(next) {
    setPage(next)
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
  function openExplain(text) {
    setExplainDraft(text)
    navigate('Explain')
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
        <div className="section">Studio</div>
        <nav>{Object.entries(pages).map(([name, Icon]) => <button key={name} disabled={!branch} aria-current={page === name ? 'page' : undefined} onClick={() => navigate(name)}>
          <Icon/>{name}
        </button>)}</nav>
      </fieldset>
      <footer><div><i/> Loopback only</div><small>127.0.0.1 · Auth token required</small></footer>
    </aside>
    <main>
      <fieldset disabled={busy} className="top">
        <Database/><strong>{file || 'Databases'}</strong>
        {branch && <><span>/</span><GitBranch/><Select label="Current branch" value={branchName} options={info.branches.map(b => b.name)} onChange={switchBranch}/></>}
        <div className="top-right">
          <span className="badge ok"><Shield size={12}/>Local</span>
          <button className="plain" aria-label="Refresh" title="Refresh" onClick={() => work(() => refresh())}><RefreshCw className={busy ? 'spin' : ''}/></button>
        </div>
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
              [HardDrive, 'File size', fmtBytes(info.bytes)],
              [GitBranch, 'Branches', info.branches.length],
              [Camera, 'Snapshots', info.branches.reduce((n, b) => n + b.snapshots.length, 0)],
            ].map(([Icon, label, value]) => <div key={label}><span><Icon/>{label}</span><strong>{value}</strong></div>)}</div>
            <section className="hero">
              <div className="section"><i/> Current branch</div>
              <h2>{branch.name}</h2>
              <p>Head #{branch.head_seq} · {branch.parent ? 'From ' + branch.parent : 'Root branch'}</p>
              <div className="actions">
                <button onClick={() => navigate('SQL editor')}><SquareTerminal/>SQL editor</button>
                <button onClick={() => navigate('Tables')}><Table2/>Table browser</button>
                <button onClick={() => navigate('Explain')}><Flame/>Explain flamegraph</button>
                <button onClick={() => navigate('Branches')}><GitBranch/>Branch DAG</button>
              </div>
              <svg viewBox="0 0 320 160" aria-hidden="true">
                <path d="M0 116H310 M30 116C160 116 80 41 200 41H310 M120 86C155 35 176 83 230 83H310"/>
                {[[56,116],[128,116],[200,116],[272,116],[214,41],[272,41],[272,83]].map(([cx,cy]) =>
                  <circle key={cx+'-'+cy} cx={cx} cy={cy} r="6"/>)}
              </svg>
            </section>
          </>}
          {page === 'Overview' && <>
            <div className="row"><h2>Branches</h2>
              <button className="plain" onClick={() => navigate('Branches')}>Manage DAG<ArrowRight/></button>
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
          {page === 'Branches' && <Branches key={key+revision} {...{ branch, context, info, work, switchBranch }}/>}
          {page === 'Tables' && <Tables key={key+revision} {...{ context, work, edit, openExplain }}/>}
          {page === 'SQL editor' && <Editor key={key} {...{ context, draft, save, busy, work, openExplain }}
            history={runs.filter(run => run.key === key)} record={run => setRuns(prev => [{ ...run, key }, ...prev].slice(0, 30))}
            sync={async () => setInfo(await api('overview', { file }))}/>}
          {page === 'Explain' && <ExplainView key={key} {...{ context, work, initialSql: explainDraft, setInitialSql: setExplainDraft }}/>}
          {page === 'Vectors' && <VectorExplorer key={key+revision} {...{ context, work, edit }}/>}
          {page === 'Inspector' && <InspectorView key={key+revision} {...{ context, work, openExplain, sync: () => refresh() }}/>}
        </fieldset>}
      </div>
    </main>
    {dialog && <Dialog action={dialog} branch={branch} onClose={() => setDialog('')} onSave={create} busy={busy} error={error}/>}
  </div>
}

/* ============================================================================
 * 1. Branch & Time-Travel DAG + Agent-Trace Diff + Read-Only Rewind Preview
 * ========================================================================== */

function computeDagLayout(branches) {
  const byName = new Map(branches.map(b => [b.name, b]))
  const childrenMap = new Map()
  const roots = []
  for (const b of branches) {
    if (b.parent && byName.has(b.parent)) {
      if (!childrenMap.has(b.parent)) childrenMap.set(b.parent, [])
      childrenMap.get(b.parent).push(b)
    } else {
      roots.push(b)
    }
  }
  const colW = 244, rowH = 96, padX = 28, padY = 24, nodeW = 196, nodeH = 66
  const positioned = new Map()
  let nextRow = 0
  const seen = new Set()
  function walk(node, depth) {
    if (seen.has(node.id)) return
    seen.add(node.id)
    const kids = (childrenMap.get(node.name) || []).sort((a, b) => a.name.localeCompare(b.name))
    const myRow = nextRow
    if (kids.length === 0) {
      nextRow += 1
    } else {
      for (const kid of kids) walk(kid, depth + 1)
    }
    const x = padX + depth * colW
    const y = padY + myRow * rowH
    positioned.set(node.name, { branch: node, x, y, w: nodeW, h: nodeH, depth, row: myRow })
  }
  for (const r of roots.sort((a, b) => (b.is_default ? 1 : 0) - (a.is_default ? 1 : 0) || a.name.localeCompare(b.name))) {
    walk(r, 0)
  }
  // Ensure any cyclic or detached nodes are still placed.
  for (const b of branches) {
    if (!positioned.has(b.name)) {
      positioned.set(b.name, { branch: b, x: padX, y: padY + nextRow++ * rowH, w: nodeW, h: nodeH, depth: 0, row: nextRow })
    }
  }
  const nodes = [...positioned.values()]
  const edges = []
  for (const n of nodes) {
    const pName = n.branch.parent
    if (pName && positioned.has(pName)) {
      const p = positioned.get(pName)
      edges.push({ from: p, to: n })
    }
  }
  const maxX = Math.max(480, ...nodes.map(n => n.x + n.w + padX))
  const maxY = Math.max(140, ...nodes.map(n => n.y + n.h + padY))
  return { nodes, edges, width: maxX, height: maxY }
}

function Branches({ branch, info, context, work, switchBranch }) {
  const others = info.branches.filter(b => b.id !== branch.id).map(b => b.name)
  const diffTargets = [
    ...(branch.parent ? [{ value: 'fork:', label: `Fork point (${branch.parent})` }] : []),
    ...others.map(n => ({ value: 'branch:' + n, label: `Branch: ${n}` })),
    ...branch.snapshots.map(s => ({ value: 'snap:' + s, label: `Snapshot: ${s}` })),
  ]
  const [target, setTarget] = useState(diffTargets[0]?.value || '')
  const [trace, setTrace] = useState(null)
  const [history, setHistory] = useState(null)
  const [preview, setPreview] = useState(null)
  const [selectedSeq, setSelectedSeq] = useState(null)

  const dag = useMemo(() => computeDagLayout(info.branches), [info.branches])

  useEffect(() => {
    let active = true
    api('history', context).then(res => { if (active) setHistory(res) }).catch(() => { if (active) setHistory({ entries: [] }) })
    return () => { active = false }
  }, [context.file, context.branch])

  function runDiff() {
    if (!target) return
    work(async () => {
      setTrace(null)
      const sepIdx = target.indexOf(':')
      const kind = sepIdx >= 0 ? target.slice(0, sepIdx) : target
      const val = sepIdx >= 0 ? target.slice(sepIdx + 1) : ''
      const params = { ...context }
      if (kind === 'branch') params.name = val
      else if (kind === 'snap') params.snapshot = val
      const report = await api('agent_diff', params)
      setTrace(report)
    })
  }

  function previewRewind(opts) {
    setSelectedSeq(opts.targetSeq ?? opts.snapshot ?? null)
    work(async () => {
      setPreview(null)
      const res = await api('rewind_preview', { ...context, ...opts })
      setPreview(res)
    })
  }

  return <>
    <div className="row"><h2>Branch DAG</h2><small>{info.branches.length} branch(es) · Click any node to switch</small></div>
    <section className="dag-wrap">
      <svg className="dag-svg" width={dag.width} height={dag.height} viewBox={`0 0 ${dag.width} ${dag.height}`} role="img" aria-label="Branch dependency graph">
        {dag.edges.map(({ from, to }) => {
          const x1 = from.x + from.w
          const y1 = from.y + from.h / 2
          const x2 = to.x
          const y2 = to.y + to.h / 2
          const mid = (x1 + x2) / 2
          const active = to.branch.id === branch.id || from.branch.id === branch.id
          return <path key={from.branch.id + '->' + to.branch.id} className={'dag-edge ' + (active ? 'active' : '')}
            d={`M ${x1} ${y1} C ${mid} ${y1}, ${mid} ${y2}, ${x2} ${y2}`}/>
        })}
        {dag.nodes.map(({ branch: b, x, y, w, h }) => {
          const active = b.id === branch.id
          const title = b.name.length > 21 ? b.name.slice(0, 20) + '…' : b.name
          return <g key={b.id} className={'dag-node ' + (active ? 'active' : '')} onClick={() => switchBranch(b.name)}>
            <rect x={x} y={y} width={w} height={h}/>
            <text x={x + 12} y={y + 23}>{title}{b.is_default ? ' ★' : ''}</text>
            <text className="meta" x={x + 12} y={y + 41}>head #{b.head_seq} · {b.parent ? `from ${b.parent.slice(0, 12)}` : 'root'}</text>
            <text className="snap" x={x + 12} y={y + 56}>{b.snapshots.length} snap{b.snapshots.length === 1 ? '' : 's'}</text>
          </g>
        })}
      </svg>
    </section>

    <div className="two-col">
      <div>
        <h2>Snapshots · {branch.name}</h2>
        <section className="pad">
          {branch.snapshots.length ? <div className="actions">
            {branch.snapshots.map(lbl => <button key={lbl} className="pill" onClick={() => previewRewind({ snapshot: lbl })} title="Preview rewind to this snapshot">
              <Camera size={13}/><code>{lbl}</code>
            </button>)}
          </div> : <p>Take a snapshot to bookmark this commit as a fork or rewind point.</p>}
          <small>Click a snapshot chip to preview changes in read-only rewind mode.</small>
        </section>
      </div>
      <div>
        <h2>History timeline · {branch.name}</h2>
        <section className="pad">
          {!history ? <p>Loading commit history…</p> : !history.entries?.length ? <div className="empty-state">
            <Clock/><span>No recorded history points yet for this branch.</span>
          </div> : <div className="timeline">
            {[...history.entries].reverse().map(e => <button key={e.commit_seq + '-' + e.lsn}
              className={'timeline-item ' + (selectedSeq === e.commit_seq ? 'selected' : '')}
              onClick={() => previewRewind({ targetSeq: e.commit_seq })}>
              <span><span className="mono">#{e.commit_seq}</span> · <code className="badge info">{e.lsn}</code> <small>{e.kind}</small></span>
              <small>{e.time}</small>
            </button>)}
          </div>}
        </section>
      </div>
    </div>

    {preview && <section className="pad">
      <div className="row">
        <h3><RotateCcw size={15}/> Read-only rewind preview</h3>
        <span className="badge ok"><Lock size={12}/>Preview only · No changes made</span>
      </div>
      <div className="diff-grid">
        <div className="kv-card"><small>Current head</small><strong>{preview.head ? `#${preview.head.commit_seq} (${preview.head.lsn})` : `#${branch.head_seq}`}</strong></div>
        <div className="kv-card"><small>Target</small><strong>{preview.target?.label ? `snap: ${preview.target.label}` : preview.target ? `#${preview.target.commit_seq} (${preview.target.lsn})` : '—'}</strong></div>
        <div className="kv-card"><small>Commits after target</small><strong>{preview.commits_to_discard}</strong></div>
      </div>
      {preview.diff?.schema_changes && <div>
        <small>Schema delta vs snapshot ({preview.diff.schema_changes.length})</small>
        {preview.diff.schema_changes.length === 0 ? <p>No schema differences.</p> :
          preview.diff.schema_changes.map((c, i) => <div className="change" key={i}>
            <span className={'badge ' + (c.destructive ? 'danger' : 'info')}>{c.kind}</span> {c.object_type} <code>{c.name}</code>
          </div>)}
      </div>}
      {preview.cli_command && <div>
        <small>To apply this rewind manually from your terminal (saves previous head as an undo branch):</small>
        <pre>{preview.cli_command}</pre>
      </div>}
    </section>}

    <h2>Branch diff · agent-trace</h2>
    <section className="pad">
      {!diffTargets.length ? <p>Create a second branch or snapshot to compare schemas and rows.</p> : <>
        <div className="actions"><code>{branch.name}</code> vs
          <Select label="Compare target" options={diffTargets} value={target} onChange={v => { setTarget(v); setTrace(null) }}/>
          <button className="primary" onClick={runDiff}><GitCompare/>Compare (agent-trace)</button>
        </div>
        {trace && <AgentTraceView trace={trace}/>}
      </>}
    </section>
  </>
}

function AgentTraceView({ trace }) {
  return <div style={{ display: 'grid', gap: 14, marginTop: 10 }}>
    <div className="row">
      <div className="actions">
        <span className={'badge ' + (trace.identical ? 'ok' : 'info')}>{trace.identical ? 'Identical' : 'Differences found'}</span>
        {trace.destructive && <span className="badge danger"><AlertTriangle size={12}/>Destructive change</span>}
        <small>base #{trace.base?.seq} ({trace.base?.kind}{trace.base?.name ? `: ${trace.base.name}` : ''}) → head #{trace.head_seq}</small>
      </div>
      <small>sequences changed: {trace.sequences_changed ?? 0}</small>
    </div>

    {trace.hazards?.length > 0 && <div className="banner danger">
      <AlertTriangle size={16}/>
      <div><strong>{trace.hazards.length} hazard(s) detected</strong>
        {trace.hazards.map((h, i) => <div key={i} style={{ marginTop: 4 }}>
          <span className="badge danger">{h.severity}</span> <code>{h.rule}</code> on <code>{h.object}</code>: {h.message}
        </div>)}
      </div>
    </div>}

    <div>
      <h3>Schema changes ({trace.schema_changes?.length || 0})</h3>
      {!trace.schema_changes?.length ? <p>No schema differences.</p> :
        trace.schema_changes.map((c, i) => <div className="change" key={i}>
          <span className={'badge ' + (c.destructive ? 'danger' : 'info')}>{c.kind}</span>{' '}
          {c.object_type} <code>{c.name}</code>{' '}
          {c.destructive && <span className="badge danger">destructive</span>}
          {c.hazard && <p><small>Hazard:</small> {c.hazard}</p>}
          {c.details?.length > 0 && <pre>{c.details.join('\n')}</pre>}
          {c.suggested_rollback && <small>Rollback: <code>{c.suggested_rollback}</code></small>}
        </div>)}
    </div>

    <div>
      <h3>Row changes ({trace.row_changes?.tables_changed || 0} table(s))</h3>
      <div className="diff-grid">
        <div className="kv-card"><small>Inserted</small><strong style={{ color: 'var(--mint)' }}>+{trace.row_changes?.inserted || 0}</strong></div>
        <div className="kv-card"><small>Updated</small><strong style={{ color: 'var(--amber)' }}>~{trace.row_changes?.updated || 0}</strong></div>
        <div className="kv-card"><small>Deleted</small><strong style={{ color: 'var(--coral)' }}>-{trace.row_changes?.deleted || 0}</strong></div>
      </div>
      {trace.row_changes?.tables?.length > 0 && <div className="scroll"><table>
        <thead><tr><th>Table</th><th>Inserted</th><th>Updated</th><th>Deleted</th></tr></thead>
        <tbody>{trace.row_changes.tables.map(t => <tr key={t.oid}>
          <td><code>{t.table}</code></td>
          <td style={{ color: 'var(--mint)' }}>+{t.only_in_head}</td>
          <td style={{ color: 'var(--amber)' }}>~{t.changed}</td>
          <td style={{ color: 'var(--coral)' }}>-{t.only_in_base}</td>
        </tr>)}</tbody>
      </table></div>}
    </div>

    {trace.suggested_rollback?.length > 0 && <div>
      <small>Suggested rollback</small>
      <pre>{trace.suggested_rollback.join('\n')}</pre>
    </div>}
  </div>
}

/* ============================================================================
 * 2. Table Data Browser (paginated, typed, safe filter & opt-in read-write)
 * ========================================================================== */

function Grid({ result, columnTypes, onEdit, onDelete }) {
  const [filter, setFilter] = useState('')
  const [start, setStart] = useState(0)
  const rows = (result.rows || []).filter(row => !filter || row.some(v => display(v).toLowerCase().includes(filter.toLowerCase())))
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
      <label className="search"><Search/><input type="search" placeholder="Quick filter loaded rows" aria-label="Filter displayed rows" value={filter} onChange={e => { setStart(0); setFilter(e.target.value) }}/></label>
      <button className="plain" onClick={download}><Download/>JSON ({rows.length})</button>
    </div>
    <div className="scroll"><table className="data">
      <thead><tr>
        {(onEdit || onDelete) && <th>Actions</th>}
        {(result.columns || []).map((c, i) => <th key={i}>{c.name}{columnTypes?.[c.name] && <small>{columnTypes[c.name]}</small>}</th>)}
      </tr></thead>
      <tbody>{visible.map((row, i) => <tr key={i}>
        {(onEdit || onDelete) && <td><div className="actions" style={{ flexWrap: 'nowrap', gap: 4 }}>
          {onEdit && <button className="plain icon-btn" title="Edit row" aria-label="Edit row" onClick={() => onEdit(row)}><Pencil size={13}/></button>}
          {onDelete && <button className="plain icon-btn" title="Delete row" aria-label="Delete row" onClick={() => onDelete(row)} style={{ color: 'var(--coral)' }}><Trash2 size={13}/></button>}
        </div></td>}
        {row.map((v, j) => <td key={j}>{v === null ? <em>NULL</em> : display(v)}</td>)}
      </tr>)}</tbody>
    </table></div>
    {rows.length > 100 && <div className="row tools">
      <button disabled={!start} onClick={() => setStart(start - 100)}>Previous</button>
      {start + 1}–{start + visible.length} of {rows.length}
      <button disabled={start + 100 >= rows.length} onClick={() => setStart(start + 100)}>Next</button>
    </div>}
    {!rows.length && <p className="pad">No rows to display.</p>}
  </>
}

function RowEditorDialog({ mode, meta, initialRow, onClose, onSave, busy, error }) {
  const ref = useRef()
  useEffect(() => { ref.current.showModal() }, [])
  const [vals, setVals] = useState(() => {
    const obj = {}
    meta.columns.forEach((c, idx) => {
      const v = initialRow ? initialRow[idx] : null
      obj[c.name] = { isNull: mode === 'insert' ? c.nullable : v === null, text: v === null || v === undefined ? '' : display(v) }
    })
    return obj
  })
  function submit(e) {
    e.preventDefault()
    const values = {}
    for (const c of meta.columns) {
      const entry = vals[c.name]
      if (mode === 'insert' && entry.isNull && c.default !== null) continue
      values[c.name] = entry.isNull ? null : entry.text
    }
    const key = {}
    if (initialRow) {
      const keyCols = meta.primary_keys.length ? meta.primary_keys : meta.columns.map(c => c.name)
      for (const kc of keyCols) {
        const idx = meta.columns.findIndex(c => c.name === kc)
        if (idx >= 0) key[kc] = initialRow[idx]
      }
    }
    onSave({ values, key })
  }
  return <dialog ref={ref} className="wide" onCancel={e => { e.preventDefault(); if (!busy) onClose() }}>
    <form onSubmit={submit}>
      <div className="row">
        <h2>{mode === 'insert' ? 'Insert row' : mode === 'update' ? 'Edit row' : 'Delete row'} · <code>{meta.table}</code></h2>
        <button type="button" aria-label="Close" disabled={busy} onClick={onClose}><X/></button>
      </div>
      {mode === 'delete' ? <div className="banner danger"><AlertTriangle size={16}/><div>Delete this row permanently from <code>{meta.schema}.{meta.table}</code>? This cannot be undone on the current branch without a snapshot or rewind.</div></div> :
        <div style={{ display: 'grid', gap: 10 }}>
          {meta.columns.map(c => {
            const st = vals[c.name]
            return <div key={c.name} style={{ display: 'grid', gap: 6, fontSize: 13 }}>
              <div className="row">
                <span><code>{c.name}</code> <small>{c.udt_name}{c.is_pk ? ' · PK' : ''}{!c.nullable ? ' · NOT NULL' : ''}</small></span>
                <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, color: 'var(--dim)' }}>
                  <input type="checkbox" checked={st.isNull} onChange={e => setVals(prev => ({ ...prev, [c.name]: { ...st, isNull: e.target.checked } }))}/>
                  NULL
                </label>
              </div>
              <input aria-label={c.name} value={st.text} disabled={st.isNull} placeholder={c.default ? `default: ${c.default}` : ''}
                onChange={e => setVals(prev => ({ ...prev, [c.name]: { isNull: false, text: e.target.value } }))}/>
            </div>
          })}
        </div>}
      {error && <p role="alert">{error}</p>}
      <div className="row">
        <button type="button" disabled={busy} onClick={onClose}>Cancel</button>
        <button disabled={busy} className={mode === 'delete' ? 'danger' : 'primary'}>
          {mode === 'insert' ? <><Plus size={14}/>Insert row</> : mode === 'update' ? <><Save size={14}/>Save changes</> : <><Trash2 size={14}/>Confirm delete</>}
        </button>
      </div>
    </form>
  </dialog>
}

const FILTER_OP_LIST = ['=', '!=', '<', '<=', '>', '>=', 'LIKE', 'ILIKE', 'IS NULL', 'IS NOT NULL']
const PAGE_SIZE = 50

function Tables({ context, work, edit, openExplain }) {
  const [tables, setTables] = useState(null)
  const [selected, setSelected] = useState(null)
  const [data, setData] = useState(null)
  const [offset, setOffset] = useState(0)
  const [sortCol, setSortCol] = useState('')
  const [sortDir, setSortDir] = useState('ASC')
  const [filterCol, setFilterCol] = useState('')
  const [filterOp, setFilterOp] = useState('=')
  const [filterVal, setFilterVal] = useState('')
  const [activeFilter, setActiveFilter] = useState(null)
  const [allowWrite, setAllowWrite] = useState(false)
  const [rowModal, setRowModal] = useState(null)
  const [modalError, setModalError] = useState('')
  const [modalBusy, setModalBusy] = useState(false)

  async function loadRows(meta, skip = 0, sCol = '', sDir = 'ASC', filt = null) {
    setSelected(meta)
    setOffset(skip)
    setSortCol(sCol)
    setSortDir(sDir)
    setActiveFilter(filt)
    const res = await api('table_rows', {
      ...context,
      schema: meta.schema,
      table: meta.table,
      limit: PAGE_SIZE,
      offset: skip,
      sortCol: sCol,
      sortDir: sDir,
      filter: filt,
    })
    setData(res)
  }

  useEffect(() => {
    work(async () => {
      const res = await api('table_meta', context)
      setTables(res.tables)
      if (res.tables.length) {
        const first = res.tables[0]
        setFilterCol(first.columns[0]?.name || '')
        await loadRows(first, 0, '', 'ASC', null)
      }
    })
  }, [])

  function selectTable(meta) {
    setFilterCol(meta.columns[0]?.name || '')
    setFilterVal('')
    setFilterOp('=')
    work(() => loadRows(meta, 0, '', 'ASC', null))
  }

  function applyFilter(e) {
    e.preventDefault()
    if (!selected) return
    const needsValue = filterOp !== 'IS NULL' && filterOp !== 'IS NOT NULL'
    if (needsValue && !filterVal) {
      work(() => loadRows(selected, 0, sortCol, sortDir, null))
      return
    }
    work(() => loadRows(selected, 0, sortCol, sortDir, { column: filterCol, op: filterOp, value: filterVal }))
  }

  async function submitRowMutation({ values, key }) {
    setModalBusy(true)
    setModalError('')
    try {
      const action = rowModal.mode === 'insert' ? 'row_insert' : rowModal.mode === 'update' ? 'row_update' : 'row_delete'
      await api(action, {
        ...context,
        schema: selected.schema,
        table: selected.table,
        allowWrite: true,
        values,
        key,
      })
      setRowModal(null)
      await loadRows(selected, offset, sortCol, sortDir, activeFilter)
    } catch (e) {
      setModalError(e.message)
    } finally {
      setModalBusy(false)
    }
  }

  if (!tables) return <p>Reading catalog…</p>
  if (!tables.length) return <section className="pad"><div className="empty-state">
    <Table2/><h3>No user tables on this branch</h3>
    <p>Open a sample script in the SQL editor to create your first table.</p>
    <button className="primary" onClick={() => edit(sample)}><SquareTerminal/>Review sample SQL</button>
  </div></section>

  const colTypes = Object.fromEntries((selected?.columns || []).map(c => [c.name, c.udt_name]))
  const currentSql = selected ? `SELECT * FROM ${selected.full_name}${sortCol ? ` ORDER BY ${quote(sortCol)} ${sortDir}` : ''} LIMIT ${PAGE_SIZE} OFFSET ${offset};` : ''

  return <div className="browser-grid">
    <section className="table-list">
      <div className="tools"><small className="section">Tables ({tables.length})</small></div>
      {tables.map(t => {
        const isSel = selected?.full_name === t.full_name
        const hasVec = t.columns.some(c => /vector/i.test(c.udt_name || c.type))
        return <button key={t.full_name} className={'table-list-item ' + (isSel ? 'selected' : '')} onClick={() => selectTable(t)}>
          <span style={{ display: 'flex', alignItems: 'center', gap: 6, minWidth: 0 }}>
            <Table2 size={14}/><span>{t.schema === 'public' ? t.table : `${t.schema}.${t.table}`}</span>
          </span>
          <small>{hasVec ? 'vec · ' : ''}{t.columns.length}</small>
        </button>
      })}
    </section>

    <div>
      {allowWrite && <div className="banner warn">
        <Unlock size={16}/><div><strong>Read-Write mode active</strong> on branch <code>{context.branch}</code>. Row inserts, edits, and deletes use quoted server-side SQL and commit immediately.</div>
      </div>}
      <section>
        <div className="row tools">
          <div className="actions">
            <strong>{selected?.full_name}</strong>
            {data?.total !== null && data?.total !== undefined && <span className="badge info">{data.total} rows</span>}
            {data?.ms !== undefined && <small>{data.ms} ms</small>}
          </div>
          <div className="actions">
            <button className={allowWrite ? 'warn-toggle' : ''} onClick={() => setAllowWrite(w => !w)}>
              {allowWrite ? <><Unlock size={14}/>Read-Write</> : <><Lock size={14}/>Read-Only</>}
            </button>
            {allowWrite && selected && <button className="primary" onClick={() => { setModalError(''); setRowModal({ mode: 'insert', row: null }) }}><Plus size={14}/>Add row</button>}
            <button onClick={() => openExplain(currentSql)}><Flame size={14}/>Explain</button>
            <button onClick={() => edit(currentSql)}><SquareTerminal size={14}/>SQL</button>
          </div>
        </div>

        {selected && <div className="schema-pills">
          {selected.columns.map(c => <span key={c.name} className={'col-pill ' + (c.is_pk ? 'pk' : /vector/i.test(c.udt_name || c.type) ? 'vec' : '')}>
            <strong>{c.name}</strong><span>{c.udt_name}</span>{c.is_pk && <span>PK</span>}{!c.nullable && <span>NN</span>}
          </span>)}
        </div>}

        {selected && <form className="filter-bar" onSubmit={applyFilter}>
          <Select label="Filter column" options={selected.columns.map(c => c.name)} value={filterCol} onChange={setFilterCol}/>
          <Select label="Filter operator" options={FILTER_OP_LIST} value={filterOp} onChange={setFilterOp}/>
          {filterOp !== 'IS NULL' && filterOp !== 'IS NOT NULL' &&
            <input placeholder="Filter value…" value={filterVal} onChange={e => setFilterVal(e.target.value)} aria-label="Filter value"/>}
          <button type="submit">Filter</button>
          {activeFilter && <button type="button" className="plain" onClick={() => { setFilterVal(''); work(() => loadRows(selected, 0, sortCol, sortDir, null)) }}>Clear</button>}
        </form>}

        {data?.statement && <Grid
          key={`${selected?.full_name}-${offset}-${sortCol}-${sortDir}-${JSON.stringify(activeFilter)}`}
          result={data.statement}
          columnTypes={colTypes}
          onEdit={allowWrite ? row => { setModalError(''); setRowModal({ mode: 'update', row }) } : null}
          onDelete={allowWrite ? row => { setModalError(''); setRowModal({ mode: 'delete', row }) } : null}
        />}

        {selected && <div className="row tools">
          <div className="actions">
            Sort <Select label="Sort column" options={['Unsorted', ...selected.columns.map(c => c.name)]} value={sortCol || 'Unsorted'}
              onChange={v => work(() => loadRows(selected, 0, v === 'Unsorted' ? '' : v, sortDir, activeFilter))}/>
            {sortCol && <Select label="Sort direction" options={['ASC', 'DESC']} value={sortDir}
              onChange={v => work(() => loadRows(selected, 0, sortCol, v, activeFilter))}/>}
          </div>
          <div className="actions">
            <button disabled={!offset} onClick={() => work(() => loadRows(selected, Math.max(0, offset - PAGE_SIZE), sortCol, sortDir, activeFilter))}>Previous</button>
            <span>Page {Math.floor(offset / PAGE_SIZE) + 1}{data?.total != null ? ` of ${Math.max(1, Math.ceil(data.total / PAGE_SIZE))}` : ''}</span>
            <button disabled={!data?.statement || data.statement.rows.length < PAGE_SIZE} onClick={() => work(() => loadRows(selected, offset + PAGE_SIZE, sortCol, sortDir, activeFilter))}>Next</button>
          </div>
        </div>}
      </section>
    </div>

    {rowModal && selected && <RowEditorDialog
      mode={rowModal.mode}
      meta={selected}
      initialRow={rowModal.row}
      onClose={() => setRowModal(null)}
      onSave={submitRowMutation}
      busy={modalBusy}
      error={modalError}
    />}
  </div>
}

/* ============================================================================
 * 3. EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) Flamegraph
 * ========================================================================== */

function flattenPlan(root, depth = 0, out = [], idRef = { n: 0 }) {
  if (!root || typeof root !== 'object') return out
  const id = idRef.n++
  const children = Array.isArray(root.Plans) ? root.Plans : []
  const totalTime = Number(root['Actual Total Time'] ?? 0) * Math.max(1, Number(root['Actual Loops'] ?? 1))
  const childTime = children.reduce((acc, ch) => acc + Number(ch['Actual Total Time'] ?? 0) * Math.max(1, Number(ch['Actual Loops'] ?? 1)), 0)
  const selfTime = Math.max(0, totalTime - childTime)
  const totalCost = Number(root['Total Cost'] ?? 0)
  const buffers = Number(root['Shared Hit Blocks'] ?? 0) + Number(root['Shared Read Blocks'] ?? 0) +
    Number(root['Shared Dirtied Blocks'] ?? 0) + Number(root['Shared Written Blocks'] ?? 0)
  out.push({ id, depth, node: root, totalTime, selfTime, totalCost, buffers })
  for (const ch of children) flattenPlan(ch, depth + 1, out, idRef)
  return out
}

function ExplainView({ context, work, initialSql, setInitialSql }) {
  const [query, setQuery] = useState(initialSql || 'SELECT 1;')
  const [analyze, setAnalyze] = useState(true)
  const [metric, setMetric] = useState('actual_time')
  const [report, setReport] = useState(null)
  const [selectedId, setSelectedId] = useState(0)

  useEffect(() => { if (initialSql) setQuery(initialSql) }, [initialSql])

  function runExplain() {
    setInitialSql(query)
    work(async () => {
      const res = await api('explain', { ...context, sql: query, analyze })
      setReport(res)
      setSelectedId(0)
    })
  }

  const rootDoc = Array.isArray(report?.plan) ? report.plan[0] : report?.plan
  const planRoot = rootDoc?.Plan || null
  const flat = useMemo(() => planRoot ? flattenPlan(planRoot) : [], [planRoot])

  const hasTiming = flat.some(f => f.totalTime > 0)
  const effectiveMetric = metric === 'actual_time' && !hasTiming ? 'cost' : metric === 'self_time' && !hasTiming ? 'cost' : metric

  const metricValue = f => {
    if (effectiveMetric === 'actual_time') return f.totalTime
    if (effectiveMetric === 'self_time') return f.selfTime
    if (effectiveMetric === 'buffers') return f.buffers
    return f.totalCost
  }
  const metricLabel = f => {
    if (effectiveMetric === 'actual_time') return f.totalTime.toFixed(3) + ' ms'
    if (effectiveMetric === 'self_time') return f.selfTime.toFixed(3) + ' ms self'
    if (effectiveMetric === 'buffers') return f.buffers + ' blks'
    return 'cost ' + f.totalCost.toFixed(2)
  }
  const maxVal = Math.max(0.0001, ...flat.map(metricValue))
  const selected = flat.find(f => f.id === selectedId) || flat[0]

  return <>
    <section className="pad">
      <label>SQL statement
        <textarea value={query} onChange={e => setQuery(e.target.value)} placeholder="SELECT * FROM seedlings ORDER BY height_cm DESC"/>
      </label>
      <div className="row">
        <div className="actions">
          <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 13 }}>
            <input type="checkbox" checked={analyze} onChange={e => setAnalyze(e.target.checked)}/>
            ANALYZE + BUFFERS
          </label>
          {analyze && <small style={{ color: 'var(--amber)' }}><AlertTriangle size={12} style={{ verticalAlign: 'middle' }}/> Executes the statement</small>}
        </div>
        <button className="primary" onClick={runExplain}><Flame size={15}/>Run EXPLAIN</button>
      </div>
    </section>

    {report && <>
      <div className="stats four">
        <div><span><Clock/>Planning time</span><strong>{rootDoc?.['Planning Time'] !== undefined ? Number(rootDoc['Planning Time']).toFixed(3) + ' ms' : '—'}</strong></div>
        <div><span><Activity/>Execution time</span><strong>{rootDoc?.['Execution Time'] !== undefined ? Number(rootDoc['Execution Time']).toFixed(3) + ' ms' : '—'}</strong></div>
        <div><span><Layers/>Plan nodes</span><strong>{flat.length}</strong></div>
        <div><span><HardDrive/>Root buffers</span><strong>{flat[0] ? (flat[0].buffers + ' blks') : '—'}</strong></div>
      </div>

      <section>
        <div className="row tools">
          <h3>Interactive Flamegraph</h3>
          <div className="actions">
            {[['actual_time', 'Actual Time'], ['self_time', 'Self Time'], ['cost', 'Total Cost'], ['buffers', 'Buffers']].map(([k, lbl]) =>
              <button key={k} className="tab" aria-selected={effectiveMetric === k} onClick={() => setMetric(k)}>{lbl}</button>)}
          </div>
        </div>
        <div className="flame-wrap">
          {flat.map(f => {
            const pct = Math.max(2, Math.min(100, (metricValue(f) / maxVal) * 100))
            const band = pct >= 65 ? 'high' : pct >= 28 ? 'mid' : 'low'
            const nodeName = f.node['Node Type'] || 'Node'
            const target = f.node['Relation Name'] || f.node['Index Name'] || ''
            return <button key={f.id} className={'flame-row ' + (selected?.id === f.id ? 'selected' : '')}
              style={{ paddingLeft: Math.min(f.depth * 22, 180) }} onClick={() => setSelectedId(f.id)}>
              <div className="flame-bar-track">
                <div className={'flame-bar ' + band} style={{ width: pct + '%' }}/>
                <div className="flame-label">
                  <span><strong>{nodeName}</strong>{target ? ` · ${target}` : ''}</span>
                  <span className="mono">{metricLabel(f)} · rows {f.node['Actual Rows'] ?? f.node['Plan Rows'] ?? '—'}</span>
                </div>
              </div>
            </button>
          })}
          {!flat.length && <p>No JSON plan returned.</p>}
        </div>
      </section>

      {selected && <section className="pad">
        <div className="row">
          <h3>{selected.node['Node Type']}{selected.node['Relation Name'] ? ` on ${selected.node['Relation Name']}` : ''}</h3>
          <small>depth {selected.depth}</small>
        </div>
        <div className="kv-grid">
          <div className="kv-card"><small>Startup Cost</small><strong>{selected.node['Startup Cost'] ?? '—'}</strong></div>
          <div className="kv-card"><small>Total Cost</small><strong>{selected.node['Total Cost'] ?? '—'}</strong></div>
          <div className="kv-card"><small>Plan Rows</small><strong>{selected.node['Plan Rows'] ?? '—'}</strong></div>
          <div className="kv-card"><small>Actual Rows</small><strong>{selected.node['Actual Rows'] ?? '—'}</strong></div>
          <div className="kv-card"><small>Loops</small><strong>{selected.node['Actual Loops'] ?? '—'}</strong></div>
          <div className="kv-card"><small>Actual Total Time</small><strong>{selected.node['Actual Total Time'] !== undefined ? selected.node['Actual Total Time'] + ' ms' : '—'}</strong></div>
          <div className="kv-card"><small>Self Time</small><strong>{hasTiming ? selected.selfTime.toFixed(3) + ' ms' : '—'}</strong></div>
          <div className="kv-card"><small>Shared Hit Blocks</small><strong>{selected.node['Shared Hit Blocks'] ?? 0}</strong></div>
          <div className="kv-card"><small>Shared Read Blocks</small><strong>{selected.node['Shared Read Blocks'] ?? 0}</strong></div>
          <div className="kv-card"><small>Shared Dirtied</small><strong>{selected.node['Shared Dirtied Blocks'] ?? 0}</strong></div>
          <div className="kv-card"><small>Shared Written</small><strong>{selected.node['Shared Written Blocks'] ?? 0}</strong></div>
        </div>
        {['Index Name', 'Index Cond', 'Filter', 'Hash Cond', 'Join Type', 'Sort Key', 'Recheck Cond'].filter(k => selected.node[k] !== undefined).map(k =>
          <div className="change" key={k}><small>{k}</small> <code>{display(selected.node[k])}</code></div>)}
      </section>}

      <details><summary>Raw EXPLAIN JSON ({report.ms} ms)</summary>
        <pre>{JSON.stringify(report.plan, null, 2)}</pre>
      </details>
    </>}
  </>
}

/* ============================================================================
 * 4. pgvector Neighbor Explorer
 * ========================================================================== */

function VectorExplorer({ context, work, edit }) {
  const [tables, setTables] = useState(null)
  const [tableKey, setTableKey] = useState('')
  const [vectorCol, setVectorCol] = useState('')
  const [textCol, setTextCol] = useState('')
  const [textQuery, setTextQuery] = useState('')
  const [metric, setMetric] = useState('cosine')
  const [limit, setLimit] = useState(10)
  const [vecInput, setVecInput] = useState('[0.9, 0.1, 0.2]')
  const [result, setResult] = useState(null)

  useEffect(() => {
    work(async () => {
      const res = await api('table_meta', context)
      const vecTables = res.tables.filter(t => t.columns.some(c => /vector/i.test(c.udt_name || c.type)))
      setTables(vecTables)
      if (vecTables.length) {
        const first = vecTables[0]
        setTableKey(first.full_name)
        setVectorCol(first.columns.find(c => /vector/i.test(c.udt_name || c.type))?.name || '')
      }
    })
  }, [])

  const selected = tables?.find(t => t.full_name === tableKey)
  const vecCols = selected?.columns.filter(c => /vector/i.test(c.udt_name || c.type)) || []
  const txtCols = selected?.columns.filter(c => !/vector/i.test(c.udt_name || c.type)) || []

  function search(e) {
    e.preventDefault()
    if (!selected) return
    work(async () => {
      const res = await api('vector_search', {
        ...context,
        schema: selected.schema,
        table: selected.table,
        vectorColumn: vectorCol,
        metric,
        queryVector: vecInput,
        limit,
        textColumn: textCol,
        textQuery,
      })
      setResult(res)
    })
  }

  if (!tables) return <p>Scanning tables for vector columns…</p>
  if (!tables.length) return <section className="pad"><div className="empty-state">
    <Compass/><h3>No vector columns detected</h3>
    <p>Enable the <code>vector</code> extension and create a table with a <code>vector(N)</code> column to explore nearest neighbors.</p>
    <button className="primary" onClick={() => edit(vectorSample)}><SquareTerminal/>Load pgvector sample SQL</button>
  </div></section>

  const distIdx = result?.statement?.columns?.findIndex(c => c.name === '_distance') ?? -1
  const maxDist = distIdx >= 0 ? Math.max(0.0001, ...result.statement.rows.map(r => Math.abs(Number(r[distIdx] || 0)))) : 1

  return <>
    <section className="pad">
      <form onSubmit={search} style={{ display: 'grid', gap: 14 }}>
        <div className="diff-grid" style={{ margin: 0 }}>
          <div style={{ display: 'grid', gap: 6, fontSize: 13 }}><span>Table</span>
            <Select label="Vector table" options={tables.map(t => t.full_name)} value={tableKey} onChange={v => {
              setTableKey(v)
              const t = tables.find(x => x.full_name === v)
              setVectorCol(t?.columns.find(c => /vector/i.test(c.udt_name || c.type))?.name || '')
              setTextCol('')
              setResult(null)
            }}/>
          </div>
          <div style={{ display: 'grid', gap: 6, fontSize: 13 }}><span>Vector column</span>
            <Select label="Vector column" options={vecCols.map(c => c.name)} value={vectorCol} onChange={setVectorCol}/>
          </div>
          <div style={{ display: 'grid', gap: 6, fontSize: 13 }}><span>Distance metric</span>
            <Select label="Metric" options={[
              { value: 'cosine', label: 'Cosine (<=>)' },
              { value: 'l2', label: 'L2 Euclidean (<->)' },
              { value: 'inner', label: 'Inner product (<#>)' },
            ]} value={metric} onChange={setMetric}/>
          </div>
          <label>Top-K limit
            <input type="number" min={1} max={200} value={limit} onChange={e => setLimit(Number(e.target.value))}/>
          </label>
        </div>
        <div className="two-col">
          <label>Query embedding (JSON array of numbers)
            <textarea value={vecInput} onChange={e => setVecInput(e.target.value)} placeholder="[0.1, 0.2, 0.3]"/>
          </label>
          <div style={{ display: 'grid', gap: 10 }}>
            <div style={{ display: 'grid', gap: 6, fontSize: 13 }}><span>Optional text filter column</span>
              <Select label="Text filter column" options={[{ value: '', label: 'None' }, ...txtCols.map(c => c.name)]} value={textCol} onChange={setTextCol}/>
            </div>
            {textCol && <label>Contains text
              <input value={textQuery} onChange={e => setTextQuery(e.target.value)} placeholder="search substring…"/>
            </label>}
          </div>
        </div>
        <div className="row">
          <small>Values are strictly validated as finite floats and quoted server-side.</small>
          <button type="submit" className="primary"><Compass size={14}/>Find neighbors</button>
        </div>
      </form>
    </section>

    {result && <section>
      <div className="row tools">
        <h3>Nearest neighbors ({result.statement.rows.length})</h3>
        <small>{result.ms} ms · {result.op}</small>
      </div>
      <div className="scroll"><table className="data">
        <thead><tr>
          <th>#</th>
          <th>Similarity</th>
          {result.statement.columns.map((c, i) => <th key={i}>{c.name}</th>)}
        </tr></thead>
        <tbody>{result.statement.rows.map((row, idx) => {
          const dist = distIdx >= 0 ? Math.abs(Number(row[distIdx] || 0)) : 0
          const score = Math.max(4, Math.round((1 - Math.min(1, dist / (maxDist * 1.1))) * 100))
          return <tr key={idx}>
            <td>{idx + 1}</td>
            <td><div className="dist-bar"><span style={{ width: score + '%' }}/></div></td>
            {row.map((v, j) => <td key={j}>{v === null ? <em>NULL</em> : display(v)}</td>)}
          </tr>
        })}</tbody>
      </table></div>
      {!result.statement.rows.length && <p className="pad">No matching vector rows found.</p>}
      <details><summary>Generated SQL</summary><pre>{result.sql}</pre></details>
    </section>}
  </>
}

/* ============================================================================
 * 5. Slow-Query Inspector, Extensions, Roles, Settings & Storage/Compaction
 * ========================================================================== */

function InspectorView({ context, work, openExplain, sync }) {
  const [sub, setSub] = useState('Slow Queries')
  const [insp, setInsp] = useState(null)
  const [stor, setStor] = useState(null)
  const [settingFilter, setSettingFilter] = useState('')
  const [confirmCompact, setConfirmCompact] = useState(false)
  const [compactReport, setCompactReport] = useState(null)

  function loadAll() {
    work(async () => {
      const i = await api('inspector', context)
      setInsp(i)
      const s = await api('storage', context)
      setStor(s)
    })
  }
  useEffect(() => { loadAll() }, [])

  function runCompact() {
    work(async () => {
      const res = await api('compact', { file: context.file, confirm: true })
      setCompactReport(res)
      setConfirmCompact(false)
      const s = await api('storage', context)
      setStor(s)
      await sync()
    })
  }

  const subTabs = [
    ['Slow Queries', Activity],
    ['Extensions', Package],
    ['Roles', Users],
    ['Settings', Settings],
    ['Storage', HardDrive],
  ]

  const space = stor?.inspect?.space || null
  const fileBytes = Number(space?.file_bytes || stor?.status?.file_len || 0)
  const reachBytes = Number(space?.reachable_bytes || 0)
  const garbageBytes = Number(space?.garbage_bytes || 0)
  const tailBytes = Number(space?.tail_bytes || 0)
  const metaBytes = Number(space?.superblock_bytes || 0)
  const denom = Math.max(1, fileBytes)

  const settingsRows = (insp?.settings?.rows || []).filter(r =>
    !settingFilter || r.some(v => display(v).toLowerCase().includes(settingFilter.toLowerCase())))

  const slowRows = insp?.slowQueries?.rows || []
  const maxSlowTotal = Math.max(0.001, ...slowRows.map(r => Number(r[2] || 0)))

  return <>
    <div className="row">
      <div className="tabs" role="tablist">
        {subTabs.map(([name, Icon]) => <button key={name} role="tab" className="tab" aria-selected={sub === name} onClick={() => setSub(name)}>
          <Icon size={14}/>{name}
        </button>)}
      </div>
      <button onClick={loadAll}><RefreshCw size={14}/>Refresh diagnostics</button>
    </div>

    {!insp && <p>Collecting diagnostics…</p>}

    {insp && sub === 'Slow Queries' && <section>
      <div className="row tools"><h3>Top queries · <code>pg_stat_statements</code></h3><small>{slowRows.length} entries</small></div>
      {!insp.slowQueries.available ? <div className="empty-state">
        <Activity/><h3>pg_stat_statements unavailable</h3>
        <p>{insp.slowQueries.reason || 'Install the extension with CREATE EXTENSION pg_stat_statements; to inspect slow queries.'}</p>
      </div> : !slowRows.length ? <div className="empty-state">
        <Activity/><h3>No recorded statements yet</h3>
        <p>Run a few queries on this branch and refresh to inspect timings and buffer usage.</p>
      </div> : <div className="scroll"><table>
        <thead><tr><th>Query</th><th>Calls</th><th>Total ms</th><th>Mean ms</th><th>Rows</th><th>Hits / Reads</th><th></th></tr></thead>
        <tbody>{slowRows.map((r, i) => {
          const [q, calls, totalMs, meanMs, rows, hit, read] = r
          const pct = Math.max(3, Math.round((Number(totalMs || 0) / maxSlowTotal) * 100))
          return <tr key={i}>
            <td><div className="sql-cell" title={display(q)}>{display(q)}</div><div className="dist-bar"><span style={{ width: pct + '%' }}/></div></td>
            <td>{calls}</td>
            <td>{fmtMs(totalMs)}</td>
            <td>{fmtMs(meanMs)}</td>
            <td>{rows}</td>
            <td>{hit ?? 0} / {read ?? 0}</td>
            <td><button className="plain" onClick={() => openExplain(display(q))}><Flame size={13}/>Explain</button></td>
          </tr>
        })}</tbody>
      </table></div>}
    </section>}

    {insp && sub === 'Extensions' && <section>
      <div className="row tools"><h3>Installed extensions · <code>pg_extension</code></h3><small>{insp.extensions.rows.length} installed</small></div>
      {!insp.extensions.available ? <div className="empty-state"><Package/><p>{insp.extensions.reason}</p></div> :
        !insp.extensions.rows.length ? <div className="empty-state"><Package/><p>No extensions installed on this branch.</p></div> :
          <div className="scroll"><table>
            <thead><tr><th>Name</th><th>Version</th><th>Schema</th><th>Relocatable</th></tr></thead>
            <tbody>{insp.extensions.rows.map(([name, ver, schema, reloc], i) => <tr key={i}>
              <td><code>{name}</code></td><td>{ver}</td><td>{schema}</td><td>{reloc ? 'yes' : 'no'}</td>
            </tr>)}</tbody>
          </table></div>}
    </section>}

    {insp && sub === 'Roles' && <section>
      <div className="row tools"><h3>Roles · <code>pg_roles</code></h3><small>{insp.roles.rows.length} roles</small></div>
      {!insp.roles.available ? <div className="empty-state"><Users/><p>{insp.roles.reason}</p></div> :
        <div className="scroll"><table>
          <thead><tr><th>Role</th><th>Attributes</th><th>Conn limit</th></tr></thead>
          <tbody>{insp.roles.rows.map(([rolname, sup, inh, cr, cdb, login, limit], i) => <tr key={i}>
            <td><code>{rolname}</code></td>
            <td><div className="actions" style={{ gap: 4 }}>
              {sup && <span className="badge warn">SUPERUSER</span>}
              {login && <span className="badge ok">LOGIN</span>}
              {cdb && <span className="badge info">CREATEDB</span>}
              {cr && <span className="badge info">CREATEROLE</span>}
              {inh && <span className="badge">INHERIT</span>}
            </div></td>
            <td>{limit}</td>
          </tr>)}</tbody>
        </table></div>}
    </section>}

    {insp && sub === 'Settings' && <section>
      <div className="row tools">
        <h3>Configuration · <code>pg_settings</code></h3>
        <label className="search"><Search/><input placeholder="Search settings…" value={settingFilter} onChange={e => setSettingFilter(e.target.value)}/></label>
      </div>
      {!insp.settings.available ? <div className="empty-state"><Settings/><p>{insp.settings.reason}</p></div> :
        <div className="scroll"><table>
          <thead><tr><th>Name</th><th>Setting</th><th>Unit</th><th>Source</th><th>Description</th></tr></thead>
          <tbody>{settingsRows.map(([name, setting, unit, _cat, desc, src], i) => <tr key={i}>
            <td><code>{name}</code></td><td><code>{display(setting)}</code></td><td>{unit || '—'}</td><td>{src || '—'}</td><td style={{ whiteSpace: 'normal', maxWidth: 380, color: 'var(--dim)' }}>{desc}</td>
          </tr>)}</tbody>
        </table></div>}
    </section>}

    {sub === 'Storage' && <>
      {compactReport?.report && <div className="banner ok">
        <Check size={16}/><div>Compacted: <strong>{fmtBytes(compactReport.report.old_file_len)}</strong> → <strong>{fmtBytes(compactReport.report.new_file_len)}</strong> (reclaimed {fmtBytes(Math.max(0, compactReport.report.old_file_len - compactReport.report.new_file_len))})</div>
      </div>}
      <div className="stats four">
        <div><span><HardDrive/>File size</span><strong>{fmtBytes(fileBytes)}</strong></div>
        <div><span><Check/>Reachable</span><strong>{space ? fmtBytes(reachBytes) : '—'}</strong></div>
        <div><span><Trash2/>Garbage</span><strong>{space ? fmtBytes(garbageBytes) : '—'}</strong></div>
        <div><span><Info/>Reclaimable</span><strong>{space ? fmtBytes(space.reclaimable_bytes) : '—'}</strong></div>
      </div>
      <section className="pad">
        <div className="row">
          <h3>Space breakdown & compaction</h3>
          <button className={space && space.reclaimable_bytes > 0 ? 'warn-toggle' : ''} onClick={() => setConfirmCompact(true)}>
            <HardDrive size={14}/>Compact database
          </button>
        </div>
        {space ? <>
          <div className="storage-bar">
            <div className="seg-reach" style={{ width: (reachBytes / denom) * 100 + '%' }} title="Reachable"/>
            <div className="seg-garbage" style={{ width: (garbageBytes / denom) * 100 + '%' }} title="Garbage"/>
            <div className="seg-tail" style={{ width: (tailBytes / denom) * 100 + '%' }} title="Tail"/>
            <div className="seg-meta" style={{ width: (metaBytes / denom) * 100 + '%' }} title="Superblocks"/>
          </div>
          <div className="legend">
            <span><i className="swatch seg-reach"/>Reachable ({fmtBytes(reachBytes)})</span>
            <span><i className="swatch seg-garbage"/>Garbage ({fmtBytes(garbageBytes)})</span>
            <span><i className="swatch seg-tail"/>Tail ({fmtBytes(tailBytes)})</span>
            <span><i className="swatch seg-meta"/>Superblocks ({fmtBytes(metaBytes)})</span>
          </div>
        </> : <p>{stor?.inspectError || 'Space report unavailable.'}</p>}
        {stor?.status && <div className="kv-grid">
          <div className="kv-card"><small>Format version</small><strong>{stor.status.format_version ?? '—'}</strong></div>
          <div className="kv-card"><small>Page size</small><strong>{stor.status.page_size ? fmtBytes(stor.status.page_size) : '—'}</strong></div>
          <div className="kv-card"><small>Commit seq</small><strong>#{stor.status.commit_seq ?? '—'}</strong></div>
          <div className="kv-card"><small>Problems</small><strong>{stor.status.problems?.length || 'none'}</strong></div>
        </div>}
      </section>
      {stor?.inspect?.branches?.some(b => b.space) && <section className="scroll"><table>
        <thead><tr><th>Branch</th><th>Pages</th><th>Exclusive pages</th><th>Retained bytes</th><th>Exclusive bytes</th></tr></thead>
        <tbody>{stor.inspect.branches.map(b => <tr key={b.id}>
          <td><code>{b.name}</code>{b.is_default && <small style={{ marginLeft: 6 }}>Default</small>}</td>
          <td>{b.space?.pages ?? '—'}</td>
          <td>{b.space?.exclusive_pages ?? '—'}</td>
          <td>{b.space ? fmtBytes(b.space.bytes) : '—'}</td>
          <td>{b.space ? fmtBytes(b.space.exclusive_bytes) : '—'}</td>
        </tr>)}</tbody>
      </table></section>}
      {confirmCompact && <CompactDialog file={context.file} onCancel={() => setConfirmCompact(false)} onConfirm={runCompact}/>}
    </>}
  </>
}

function CompactDialog({ file, onCancel, onConfirm }) {
  const ref = useRef()
  useEffect(() => { ref.current.showModal() }, [])
  return <dialog ref={ref} onCancel={e => { e.preventDefault(); onCancel() }}>
    <div style={{ display: 'grid', gap: 14 }}>
      <div className="row"><h2>Compact database?</h2><button aria-label="Close" onClick={onCancel}><X/></button></div>
      <div className="banner warn"><AlertTriangle size={16}/><div>Rewriting <code>{file}</code> removes unreachable garbage pages and requires exclusive access. All active branches and snapshots remain intact.</div></div>
      <div className="row">
        <button onClick={onCancel}>Cancel</button>
        <button className="primary" onClick={onConfirm}>Run compaction</button>
      </div>
    </div>
  </dialog>
}

/* ============================================================================
 * SQL Editor (CodeMirror 6)
 * ========================================================================== */

const colors = syntaxHighlighting(HighlightStyle.define([
  { tag: tags.keyword, color: '#83ebaf' },
  { tag: tags.name, color: '#e8edef' },
  { tag: tags.comment, color: '#8c99ab' },
  { tag: [tags.string, tags.number, tags.bool], color: '#f3c979' },
  { tag: [tags.typeName, tags.operator], color: '#b4b8fa' },
  { tag: tags.invalid, color: '#ffbdb2' },
]))

function Editor({ context, draft, save, busy, work, history, record, sync, openExplain }) {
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
  function currentText() {
    const { state } = editor.current
    const { from, to } = state.selection.main
    return from === to ? state.doc.toString() : state.sliceDoc(from, to)
  }
  execute.current = () => {
    if (busy) return
    const text = currentText()
    setResult(null)
    setShowHistory(false)
    work(async () => {
      const report = await api('query', { ...context, sql: text })
      setResult(report)
      record({ sql: text, ms: report.ms })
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
        <div className="actions">
          <button className="plain" onClick={() => replace(sample)}>Load sample</button>
          <button className="plain" onClick={() => openExplain(currentText())}><Flame size={14}/>Explain plan</button>
          <button className="plain" onClick={() => setShowHistory(!showHistory)}><History/>History ({history.length})</button>
        </div>
      </div>
      {showHistory && <div className="history">
        {history.map(({ sql: q, ms }, i) => <button key={i} onClick={() => replace(q)}><span>{q}</span>{ms} ms</button>)}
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
      {s.notices.map((notice, i) => <pre key={i}>{notice}</pre>)}
      {s.earlier?.map((r, i) => <Grid key={i} result={r}/>)}
      {s.rows && <Grid result={s}/>}
      {s.copy_data && <pre>{s.copy_data}</pre>}
    </section>)}
  </>
}

createRoot(document.getElementById('root')).render(<App/>)
