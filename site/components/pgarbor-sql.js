// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
/**
 * Zero-dependency embeddable `<pgarbor-sql>` Web Component.
 *
 * Usage:
 *   <pgarbor-sql>SELECT 'hello' AS greeting, 42 AS answer;</pgarbor-sql>
 *
 * Plug in an engine callback or WASM loader:
 *   const el = document.querySelector('pgarbor-sql');
 *   el.engine = async (sql) => wasm.exec(sql);
 *   // or:
 *   el.loadWasm = async () => { await init(); return { exec }; };
 *
 * Attributes:
 *   - `sql`: Initial SQL text (falls back to element textContent).
 *   - `wasm-src`: Optional ES module URL exporting a default init() or exec(sql).
 *   - `autorun`: If present, runs the initial SQL on connect.
 *   - `max-rows`: Maximum rendered rows per table (default 200).
 *
 * Security: All SQL, column names, cell values, tags, and errors are rendered strictly via
 * `textContent` and DOM node creation (never `innerHTML` with dynamic data).
 */

const STYLES = `
:host {
  --pga-bg: #111318;
  --pga-surface: #181c24;
  --pga-border: #2a3140;
  --pga-text: #e6eaf2;
  --pga-muted: #93a0b8;
  --pga-accent: #4c8dff;
  --pga-accent-hover: #67a0ff;
  --pga-error-bg: #2c1518;
  --pga-error-border: #80343d;
  --pga-error-text: #ffb3ba;
  --pga-null: #75829a;
  --pga-font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  --pga-font-sans: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
  display: block;
  font-family: var(--pga-font-sans);
  color: var(--pga-text);
  background: var(--pga-bg);
  border: 1px solid var(--pga-border);
  border-radius: 10px;
  overflow: hidden;
}
.toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 8px 12px;
  background: var(--pga-surface);
  border-bottom: 1px solid var(--pga-border);
}
.title {
  font-size: 12px;
  font-weight: 600;
  letter-spacing: 0.04em;
  text-transform: uppercase;
  color: var(--pga-muted);
}
.actions {
  display: flex;
  align-items: center;
  gap: 8px;
}
.status {
  font-size: 12px;
  color: var(--pga-muted);
  font-variant-numeric: tabular-nums;
}
button {
  appearance: none;
  border: 1px solid transparent;
  border-radius: 6px;
  padding: 5px 12px;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
  background: var(--pga-accent);
  color: #fff;
}
button:hover:not(:disabled) { background: var(--pga-accent-hover); }
button:disabled { opacity: 0.6; cursor: not-allowed; }
textarea {
  display: block;
  width: 100%;
  box-sizing: border-box;
  min-height: 92px;
  padding: 12px;
  border: 0;
  border-bottom: 1px solid var(--pga-border);
  background: var(--pga-bg);
  color: var(--pga-text);
  font-family: var(--pga-font-mono);
  font-size: 13px;
  line-height: 1.5;
  resize: vertical;
  outline: none;
}
textarea:focus { box-shadow: inset 0 0 0 1px var(--pga-accent); }
.output { padding: 12px; display: flex; flex-direction: column; gap: 12px; }
.output:empty { display: none; }
.table-wrap { overflow-x: auto; border: 1px solid var(--pga-border); border-radius: 6px; }
table {
  width: 100%;
  border-collapse: collapse;
  font-family: var(--pga-font-mono);
  font-size: 12px;
}
th, td {
  padding: 6px 10px;
  border-bottom: 1px solid var(--pga-border);
  text-align: left;
  vertical-align: top;
  white-space: pre-wrap;
  word-break: break-word;
}
th { background: var(--pga-surface); color: var(--pga-muted); font-weight: 600; }
tr:last-child td { border-bottom: 0; }
.null { color: var(--pga-null); font-style: italic; }
.meta { font-size: 12px; color: var(--pga-muted); font-family: var(--pga-font-mono); }
.error {
  padding: 10px 12px;
  border: 1px solid var(--pga-error-border);
  border-radius: 6px;
  background: var(--pga-error-bg);
  color: var(--pga-error-text);
  font-family: var(--pga-font-mono);
  font-size: 12px;
  white-space: pre-wrap;
}
.error-title { font-weight: 700; margin-bottom: 4px; }
.error-extra { margin-top: 4px; opacity: 0.9; }
`;

function normalizeResult(raw) {
  let payload = raw;
  if (typeof raw === 'string') {
    payload = JSON.parse(raw);
  }
  if (!payload || typeof payload !== 'object') {
    throw new Error('Engine returned an empty or non-object result.');
  }
  if (payload.ok === false) {
    const err = payload.error || {};
    return {
      ok: false,
      error: {
        sqlstate: err.sqlstate ? String(err.sqlstate) : 'XX000',
        message: err.message ? String(err.message) : 'Query failed',
        detail: err.detail ? String(err.detail) : null,
        hint: err.hint ? String(err.hint) : null,
      },
    };
  }
  if (Array.isArray(payload.results)) {
    return { ok: true, results: payload.results };
  }
  if (Array.isArray(payload.columns) && Array.isArray(payload.rows)) {
    return {
      ok: true,
      results: [{
        columns: payload.columns.map(c => (typeof c === 'string' ? { name: c } : c)),
        rows: payload.rows,
        tag: payload.tag || '',
      }],
    };
  }
  throw new Error('Unsupported query result shape from engine callback.');
}

function createEl(doc, tag, className, text) {
  const el = doc.createElement(tag);
  if (className) el.className = className;
  if (text !== undefined && text !== null) el.textContent = String(text);
  return el;
}

const BaseElement = typeof HTMLElement === 'function' ? HTMLElement : class {};

export class PgarborSqlElement extends BaseElement {
  static get observedAttributes() {
    return ['sql', 'wasm-src', 'max-rows'];
  }

  constructor() {
    super();
    this._engine = null;
    this._loadWasm = null;
    this._wasmModule = null;
    this._running = false;
    this._built = false;
    this._editor = null;
    this._runBtn = null;
    this._status = null;
    this._output = null;
    if (typeof this.attachShadow === 'function') {
      this._shadow = this.attachShadow({ mode: 'open' });
    }
  }

  get engine() {
    return this._engine;
  }

  set engine(fn) {
    this._engine = typeof fn === 'function' ? fn : null;
  }

  get loadWasm() {
    return this._loadWasm;
  }

  set loadWasm(fn) {
    this._loadWasm = typeof fn === 'function' ? fn : null;
    this._wasmModule = null;
  }

  get value() {
    return this._editor ? this._editor.value : (this.getAttribute('sql') ?? '');
  }

  set value(sql) {
    const text = String(sql ?? '');
    if (this._editor) this._editor.value = text;
  }

  get maxRows() {
    const raw = Number(this.getAttribute('max-rows'));
    return Number.isInteger(raw) && raw > 0 ? raw : 200;
  }

  connectedCallback() {
    this._renderShell();
    if (this.hasAttribute('autorun')) {
      this.run();
    }
  }

  attributeChangedCallback(name, _oldValue, newValue) {
    if (name === 'sql' && this._editor && newValue !== null) {
      this._editor.value = newValue;
    } else if (name === 'wasm-src') {
      this._wasmModule = null;
    }
  }

  _renderShell() {
    if (this._built || !this._shadow) return;
    this._built = true;
    const doc = this.ownerDocument;

    const style = createEl(doc, 'style', '', STYLES);
    const toolbar = createEl(doc, 'div', 'toolbar');
    const title = createEl(doc, 'span', 'title', 'PGArbor SQL');
    const actions = createEl(doc, 'div', 'actions');
    const status = createEl(doc, 'span', 'status', 'Ready');
    const runBtn = createEl(doc, 'button', '', 'Run');
    runBtn.type = 'button';
    runBtn.addEventListener('click', () => { this.run(); });

    actions.appendChild(status);
    actions.appendChild(runBtn);
    toolbar.appendChild(title);
    toolbar.appendChild(actions);

    const editor = createEl(doc, 'textarea');
    editor.setAttribute('aria-label', 'SQL query');
    editor.setAttribute('spellcheck', 'false');
    editor.value = this.getAttribute('sql') ?? (this.textContent || '').trim();
    editor.addEventListener('keydown', (event) => {
      if ((event.metaKey || event.ctrlKey) && event.key === 'Enter') {
        event.preventDefault();
        this.run();
      }
    });

    const output = createEl(doc, 'div', 'output');

    this._shadow.appendChild(style);
    this._shadow.appendChild(toolbar);
    this._shadow.appendChild(editor);
    this._shadow.appendChild(output);

    this._editor = editor;
    this._runBtn = runBtn;
    this._status = status;
    this._output = output;
  }

  async _resolveEngine() {
    if (this._engine) return this._engine;
    if (!this._wasmModule) {
      if (this._loadWasm) {
        this._wasmModule = await this._loadWasm();
      } else {
        const src = this.getAttribute('wasm-src');
        if (!src) {
          throw new Error('No SQL engine configured. Assign `element.engine`, `element.loadWasm`, or set `wasm-src`.');
        }
        const mod = await import(/* @vite-ignore */ src);
        if (typeof mod.default === 'function') {
          await mod.default();
        }
        this._wasmModule = mod;
      }
    }
    if (this._wasmModule && typeof this._wasmModule.exec === 'function') {
      return (sql) => this._wasmModule.exec(sql);
    }
    throw new Error('Loaded WASM module does not expose an `exec(sql)` function.');
  }

  _clearOutput() {
    if (!this._output) return;
    while (this._output.firstChild) {
      this._output.removeChild(this._output.firstChild);
    }
  }

  _renderError(err) {
    if (!this._output) return;
    this._clearOutput();
    const doc = this.ownerDocument;
    const box = createEl(doc, 'div', 'error');
    const code = err.sqlstate ? `${err.sqlstate}: ` : '';
    box.appendChild(createEl(doc, 'div', 'error-title', `${code}${err.message || String(err)}`));
    if (err.detail) {
      box.appendChild(createEl(doc, 'div', 'error-extra', `DETAIL: ${err.detail}`));
    }
    if (err.hint) {
      box.appendChild(createEl(doc, 'div', 'error-extra', `HINT: ${err.hint}`));
    }
    this._output.appendChild(box);
  }

  _renderResults(results) {
    if (!this._output) return;
    this._clearOutput();
    const doc = this.ownerDocument;
    const limit = this.maxRows;

    for (const stmt of results) {
      const cols = Array.isArray(stmt.columns) ? stmt.columns : [];
      const rows = Array.isArray(stmt.rows) ? stmt.rows : [];
      if (cols.length > 0) {
        const wrap = createEl(doc, 'div', 'table-wrap');
        const table = createEl(doc, 'table');
        const thead = createEl(doc, 'thead');
        const headRow = createEl(doc, 'tr');
        for (const col of cols) {
          const name = typeof col === 'string' ? col : (col?.name ?? '');
          headRow.appendChild(createEl(doc, 'th', '', name));
        }
        thead.appendChild(headRow);
        table.appendChild(thead);

        const tbody = createEl(doc, 'tbody');
        const shown = rows.slice(0, limit);
        for (const row of shown) {
          const tr = createEl(doc, 'tr');
          const cells = Array.isArray(row) ? row : [];
          for (let i = 0; i < cols.length; i += 1) {
            const val = cells[i];
            if (val === null || val === undefined) {
              tr.appendChild(createEl(doc, 'td', 'null', 'NULL'));
            } else {
              tr.appendChild(createEl(doc, 'td', '', val));
            }
          }
          tbody.appendChild(tr);
        }
        table.appendChild(tbody);
        wrap.appendChild(table);
        this._output.appendChild(wrap);

        if (rows.length > limit) {
          this._output.appendChild(createEl(doc, 'div', 'meta', `Showing ${limit} of ${rows.length} rows`));
        }
      }
      if (stmt.tag) {
        this._output.appendChild(createEl(doc, 'div', 'meta', stmt.tag));
      }
    }
  }

  async run(sqlOverride) {
    if (this._running) return null;
    this._renderShell();
    const sql = sqlOverride !== undefined ? String(sqlOverride) : this.value;
    if (sqlOverride !== undefined && this._editor) this._editor.value = sql;
    if (!sql.trim()) {
      this._renderError({ sqlstate: '', message: 'Enter one or more SQL statements to run.' });
      return null;
    }

    this._running = true;
    if (this._runBtn) this._runBtn.disabled = true;
    if (this._status) this._status.textContent = 'Running...';
    const start = typeof performance !== 'undefined' ? performance.now() : Date.now();
    try {
      const exec = await this._resolveEngine();
      const normalized = normalizeResult(await exec(sql));
      const elapsed = Math.round((typeof performance !== 'undefined' ? performance.now() : Date.now()) - start);
      if (!normalized.ok) {
        this._renderError(normalized.error);
        if (this._status) this._status.textContent = `Error (${elapsed} ms)`;
      } else {
        this._renderResults(normalized.results);
        if (this._status) this._status.textContent = `OK (${elapsed} ms)`;
      }
      return normalized;
    } catch (err) {
      const elapsed = Math.round((typeof performance !== 'undefined' ? performance.now() : Date.now()) - start);
      this._renderError({
        sqlstate: err?.sqlstate || '',
        message: err?.message || String(err),
        detail: err?.detail || null,
        hint: err?.hint || null,
      });
      if (this._status) this._status.textContent = `Error (${elapsed} ms)`;
      return { ok: false, error: { message: err?.message || String(err) } };
    } finally {
      this._running = false;
      if (this._runBtn) this._runBtn.disabled = false;
    }
  }
}

export { normalizeResult };

if (typeof customElements !== 'undefined' && !customElements.get('pgarbor-sql')) {
  customElements.define('pgarbor-sql', PgarborSqlElement);
}
