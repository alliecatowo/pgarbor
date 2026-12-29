// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import {comparison,compareRows} from './compare.mjs';
import {spawn,spawnSync} from 'node:child_process';
import {homedir} from 'node:os';
import {closeSync,constants as fsConstants,fstatSync,lstatSync,openSync,readSync} from 'node:fs';
import {isAbsolute,join} from 'node:path';
import {StringDecoder} from 'node:string_decoder';
import {isDeepStrictEqual} from 'node:util';

const branch = {type:'string', pattern:'^[A-Za-z0-9_][A-Za-z0-9_./-]{0,127}$'};
const compareTool = {
  name:'compare_rows',
  description:'Compare selected columns of one public table by key, from base to branch. Up to 500 rows per branch. Counts only unless examples requested. Text values preserve large integers.',
  annotations:{readOnlyHint:true,destructiveHint:false,idempotentHint:true,openWorldHint:false},
  inputSchema:{type:'object',properties:{base:branch,branch,...comparison},required:['base','branch','table','keys','columns'],additionalProperties:false}
};
const legacyTools = [
  ['branches','List branches in the configured PGArbor file.',{}],
  ['tables','List public tables on a branch.',{branch}],
  ['schema_diff','Compare schema with the fork point or a named base branch head. Excludes row changes.',{branch,base:branch},['branch']],
  ['compare_rows',compareTool.description,{base:branch,branch,...comparison},['base','branch','table','keys','columns']],
  ['query','Run read-only SQL on a branch. Use LIMIT and explicit columns.',{branch,sql:{type:'string',minLength:1,maxLength:16384}}]
].map(([name,description,properties,required=Object.keys(properties)]) => ({
  name,description,
  annotations:{readOnlyHint:true,destructiveHint:false,idempotentHint:true,openWorldHint:false},
  inputSchema:{type:'object',properties,required,additionalProperties:false}
}));
const legacySchemaMap = new Map(legacyTools.map(t => [t.name, t.inputSchema]));

const config = join(homedir(), '.pgarbor', 'agent-db');
const override = process.env.PGARBOR_AGENT_DB;
const MAX_AGENT_DB_CONFIG_BYTES = 65536;
function selectedFile() {
  if (override) return override;
  let fd;
  try {
    const st = lstatSync(config,{throwIfNoEntry:false});
    if (!st?.isFile()) return undefined;
    const flags = fsConstants.O_RDONLY | (fsConstants.O_NOFOLLOW ?? 0) | (fsConstants.O_NONBLOCK ?? 0);
    fd = openSync(config, flags);
    if (!fstatSync(fd).isFile()) return undefined;
    const buf = Buffer.allocUnsafe(MAX_AGENT_DB_CONFIG_BYTES + 1);
    let total = 0;
    while (total < buf.length) {
      const n = readSync(fd,buf,total,buf.length - total,null);
      if (n === 0) break;
      total += n;
    }
    if (total > MAX_AGENT_DB_CONFIG_BYTES) return undefined;
    return buf.subarray(0,total).toString('utf8').trimEnd();
  } catch { return undefined; }
  finally { if (fd !== undefined) { try { closeSync(fd); } catch {} } }
}
const db = selectedFile();
const bin = process.env.PGARBOR_BIN || 'pgarbor';

const envReadOnly =
  process.env.PGARBOR_AGENT_READONLY === '1' ||
  process.env.PGARBOR_AGENT_READONLY === 'true';
const envMode = (process.env.PGARBOR_AGENT_MODE || '').trim().toLowerCase();
const readOnly = envReadOnly || envMode !== 'read-write';

function isValidDbPath(file) {
  return Boolean(file && isAbsolute(file) && file.endsWith('.pga') && lstatSync(file,{throwIfNoEntry:false})?.isFile());
}

function dbMissingMessage() {
  return 'Set ' + (override ? 'PGARBOR_AGENT_DB' : '~/.pgarbor/agent-db') + ' to the absolute path of one regular .pga file and restart the host.';
}

function hasNativeMcp() {
  const res = spawnSync(bin, ['mcp', '--help'], {encoding:'utf8', timeout:10000});
  return !res.error && res.status === 0;
}

const nativeAvailable = hasNativeMcp();
const versions = ['2025-11-25','2025-06-18','2025-03-26','2024-11-05'];

function valid(value, schema) {
  if (schema.type==='integer') return Number.isInteger(value) && value>=schema.minimum && value<=schema.maximum;
  if (schema.type==='array') return Array.isArray(value) && value.length>=schema.minItems &&
    value.length<=schema.maxItems && new Set(value).size===value.length && value.every(v=>valid(v,schema.items));
  return typeof value==='string' && (schema.pattern ? new RegExp(schema.pattern).test(value) :
    value.trim().length>0 && value.length<=schema.maxLength && !value.includes('\0'));
}

function validateLegacy(name, args={}) {
  const schema = legacySchemaMap.get(name);
  if (!schema || !args || typeof args!=='object' || Array.isArray(args) ||
      Object.keys(args).some(k=>!Object.hasOwn(schema.properties,k) || !valid(args[k],schema.properties[k])) ||
      schema.required.some(k=>!Object.hasOwn(args,k)))
    throw new Error('Invalid tool or arguments. Check tools/list.');
}

function execute(command, input, deadline) {
  const timeout = Math.ceil(deadline - performance.now());
  if (timeout <= 0) throw Error('CLI exceeded 10 seconds.');
  const result = spawnSync(bin, ['--json',...command,'--db',db],
    {input, encoding:'utf8', timeout, killSignal:'SIGKILL', maxBuffer:262144});
  if (result.error) throw new Error(result.error.code==='ENOENT' ? 'Install pgarbor on PATH.' :
    'CLI failed or exceeded 10 seconds or 256 KiB. Narrow the query.');
  if (result.status!==0) throw new Error(result.stderr.trim() || 'PGArbor failed.');
  return result.stdout.trim(); // Keep int8 and numeric values as emitted by the CLI.
}

function buildNativeArgs() {
  const args = ['mcp'];
  if (readOnly) args.push('--read-only');
  if (process.env.PGARBOR_MCP_ALLOW_PROTECTED_WRITES === '1') args.push('--allow-protected-writes');
  const protectList = (process.env.PGARBOR_MCP_PROTECT || '')
    .split(',')
    .map(s => s.trim())
    .filter(Boolean);
  for (const name of protectList) args.push(`--protect=${name}`);
  if (process.env.PGARBOR_MCP_AUDIT_LOG) args.push(`--audit-log=${process.env.PGARBOR_MCP_AUDIT_LOG}`);
  args.push('--', db);
  return args;
}

const MAX_STDERR_TAIL = 16384;
const MAX_STDIN_LINE_BYTES = 16 * 1024 * 1024;

class NativeBridge {
  constructor() {
    this.child = null;
    this.nextId = 1;
    this.pending = new Map();
    this.closed = false;
    this.stderrTail = '';
  }

  failAll(err, target = this.child) {
    if (target && this.child !== target) return;
    if (this.closed && this.pending.size === 0) return;
    this.closed = true;
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(err);
    }
    this.pending.clear();
    if (target && this.child === target) {
      this.child = null;
      try { target.kill('SIGKILL'); } catch {}
    }
  }

  ensureStarted() {
    if (this.child && !this.closed) return;
    if (!isValidDbPath(db)) throw new Error(dbMissingMessage());
    const child = spawn(bin, buildNativeArgs(), {stdio:['pipe','pipe','pipe']});
    this.child = child;
    this.closed = false;
    this.stderrTail = '';
    const failAll = err => this.failAll(err, child);
    const handleResponseLine = line => {
      if (this.child !== child || !line.trim()) return;
      let msg;
      try { msg = JSON.parse(line); } catch { return; }
      const entry = this.pending.get(msg.id);
      if (!entry) return;
      this.pending.delete(msg.id);
      clearTimeout(entry.timer);
      entry.resolve(msg);
    };
    const stderrDecoder = new StringDecoder('utf8');
    if (child.stderr) {
      // Continuously drain stderr so the child cannot deadlock when output exceeds the OS pipe buffer.
      child.stderr.on('data', chunk => {
        if (this.child !== child) return;
        const text = typeof chunk === 'string' ? chunk : stderrDecoder.write(chunk);
        this.stderrTail = (this.stderrTail + text).slice(-MAX_STDERR_TAIL);
      });
      child.stderr.on('end', () => {
        if (this.child !== child) return;
        const rest = stderrDecoder.end();
        if (rest) this.stderrTail = (this.stderrTail + rest).slice(-MAX_STDERR_TAIL);
      });
      child.stderr.on('error', () => { if (this.child !== child) return; });
    }
    if (child.stdin) {
      child.stdin.on('error', err => {
        if (this.child !== child) return;
        failAll(err);
      });
    }
    if (child.stdout) {
      let chunks = [];
      let buffered = 0;
      let dropping = false;
      const failOversize = () => {
        chunks = [];
        buffered = 0;
        dropping = true;
        failAll(new Error(`pgarbor mcp response line exceeded ${MAX_STDIN_LINE_BYTES} bytes`));
        this.child = null;
        try { child.kill('SIGKILL'); } catch {}
      };
      child.stdout.on('data', raw => {
        if (this.child !== child) return;
        let chunk = Buffer.isBuffer(raw) ? raw : Buffer.from(raw);
        while (chunk.length > 0 && this.child === child) {
          const nl = chunk.indexOf(0x0a);
          if (dropping) {
            if (nl === -1) break;
            dropping = false;
            chunk = chunk.subarray(nl + 1);
            continue;
          }
          if (nl === -1) {
            if (buffered + chunk.length > MAX_STDIN_LINE_BYTES) {
              failOversize();
              return;
            }
            chunks.push(chunk);
            buffered += chunk.length;
            break;
          }
          const part = chunk.subarray(0, nl);
          if (buffered + part.length > MAX_STDIN_LINE_BYTES) {
            failOversize();
            return;
          }
          chunks.push(part);
          const line = Buffer.concat(chunks, buffered + part.length).toString('utf8');
          chunks = [];
          buffered = 0;
          handleResponseLine(line);
          chunk = chunk.subarray(nl + 1);
        }
      });
      child.stdout.on('end', () => {
        if (this.child !== child) return;
        if (!dropping && buffered > 0) {
          const line = Buffer.concat(chunks, buffered).toString('utf8');
          chunks = [];
          buffered = 0;
          handleResponseLine(line);
        }
      });
      child.stdout.on('error', err => {
        if (this.child !== child) return;
        failAll(err);
      });
    }
    child.on('error', err => {
      if (this.child !== child) return;
      failAll(err);
    });
    child.on('exit', (code, signal) => {
      if (this.child !== child) return;
      const detail = this.stderrTail.trim();
      const suffix = detail ? `: ${detail.split('\n').slice(-3).join(' | ')}` : '';
      failAll(new Error(`pgarbor mcp exited (${code ?? signal ?? 'signal'})${suffix}`));
      this.child = null;
    });
  }

  writeLine(payload, onError) {
    const stdin = this.child?.stdin;
    if (!stdin || this.closed || stdin.destroyed || stdin.writableEnded) {
      if (onError) onError(new Error('pgarbor mcp stdin is closed'));
      return false;
    }
    try {
      stdin.write(JSON.stringify(payload) + '\n', err => {
        if (err && onError) onError(err);
      });
      return true;
    } catch (err) {
      if (onError) onError(err);
      return false;
    }
  }

  request(method, params, timeoutMs = 15000) {
    this.ensureStarted();
    const id = this.nextId++;
    const payload = params === undefined
      ? {jsonrpc:'2.0', id, method}
      : {jsonrpc:'2.0', id, method, params};
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const err = new Error(`pgarbor mcp timed out on ${method}`);
        this.pending.delete(id);
        reject(err);
        const stuck = this.child;
        this.child = null;
        this.closed = true;
        for (const entry of this.pending.values()) {
          clearTimeout(entry.timer);
          entry.reject(err);
        }
        this.pending.clear();
        if (stuck) {
          try { stuck.kill('SIGKILL'); } catch {}
        }
      }, timeoutMs);
      this.pending.set(id, {resolve, reject, timer});
      this.writeLine(payload, err => {
        const entry = this.pending.get(id);
        if (!entry) return;
        this.pending.delete(id);
        clearTimeout(entry.timer);
        entry.reject(err);
      });
    });
  }

  notify(method, params) {
    if (!this.child || this.closed) return;
    const payload = params === undefined
      ? {jsonrpc:'2.0', method}
      : {jsonrpc:'2.0', method, params};
    this.writeLine(payload);
  }

  async close() {
    if (!this.child || this.closed) return;
    const child = this.child;
    this.closed = true;
    if (child.exitCode !== null || child.signalCode !== null) {
      this.failAll(new Error('pgarbor mcp closed'), child);
      this.child = null;
      return;
    }
    await new Promise(resolve => {
      let settled = false;
      let forceTimer = null;
      const done = () => {
        if (settled) return;
        settled = true;
        clearTimeout(termTimer);
        if (forceTimer) clearTimeout(forceTimer);
        if (this.child === child) this.child = null;
        resolve();
      };
      const termTimer = setTimeout(() => {
        try { child.kill('SIGTERM'); } catch {}
        forceTimer = setTimeout(() => {
          try { child.kill('SIGKILL'); } catch {}
          this.failAll(new Error('pgarbor mcp forcefully closed'), child);
          done();
        }, 500);
        forceTimer.unref?.();
      }, 1000);
      termTimer.unref?.();
      child.once('exit', done);
      try {
        if (child.stdin && !child.stdin.destroyed && !child.stdin.writableEnded) {
          child.stdin.end();
        }
      } catch {}
    });
  }
}

const bridge = new NativeBridge();

const quoteIdent = id => '"' + id.replaceAll('"', '""') + '"';
function indexRows(rows, width) {
  const map = new Map();
  for (const row of rows) {
    const key = row.slice(0, width);
    const id = JSON.stringify(key);
    if (key.includes(null) || map.has(id))
      throw Error('Each key must be non-null and unique on both branches. Try a composite key.');
    map.set(id, {key, values:row.slice(width)});
  }
  return map;
}

async function callNativeTool(name, args) {
  const resp = await bridge.request('tools/call', {name, arguments:args});
  if (resp.error) throw new Error(resp.error.message || 'Native MCP error.');
  const result = resp.result;
  const text = result?.content?.[0]?.text ?? '{}';
  if (result?.isError) throw new Error(text);
  return JSON.parse(text);
}

async function compareRowsViaBridge({base, branch:target, table, keys, columns, examples = 0}) {
  const limit = 500;
  const fields = [...keys, ...columns];
  if (base === target || new Set(fields).size !== fields.length)
    throw Error('Choose distinct branches and non-overlapping key and value columns.');
  const source = '"public".' + quoteIdent(table);
  const sql =
    'SELECT ' + fields.map(quoteIdent).join(',') + ' FROM ' + source + ' LIMIT 0;\n' +
    'SELECT ' + fields.map(k => quoteIdent(k) + '::text AS ' + quoteIdent(k)).join(',') +
    ' FROM ' + source + ' LIMIT ' + (limit + 1);
  async function heads() {
    const {branches} = await callNativeTool('pgarbor_branch_list', {});
    return [base, target].map(name => {
      const head = branches.find(b => b.name === name && !b.deleted);
      if (!head?.id || !Number.isSafeInteger(head.head_seq))
        throw Error('Cannot verify an active branch head.');
      return {name, id:head.id, sequence:head.head_seq};
    });
  }
  async function project(name) {
    const report = await callNativeTool('pgarbor_query', {branch:name, sql});
    const [meta, data] = report.statements || [];
    if (!meta || !data || meta.columns?.length !== fields.length || data.columns?.length !== fields.length ||
        !fields.every((field, i) => meta.columns[i].name === field && Number.isInteger(meta.columns[i].type_oid) &&
          data.columns[i].name === field && data.columns[i].type_oid === 25) ||
        !Array.isArray(data.rows) || data.tag !== 'SELECT ' + data.rows.length ||
        !data.rows.every(row => Array.isArray(row) && row.length === fields.length &&
          row.every(v => v === null || typeof v === 'string')))
      throw Error('Unexpected query projection. Check your CLI version and selected columns.');
    if (data.rows.length > limit)
      throw Error('Comparison exceeds 500 rows. Use pgarbor_query for a narrower sample.');
    return {types:meta.columns.map(c => c.type_oid), rows:indexRows(data.rows, keys.length)};
  }
  const initial = await heads();
  const left = await project(base);
  const right = await project(target);
  if (!isDeepStrictEqual(initial, await heads()))
    throw Error('Branch heads changed during comparison. Close writers and retry.');
  if (!isDeepStrictEqual(left.types, right.types))
    throw Error('Selected column types differ. Review schema changes first.');
  const counts = {added:0, removed:0, changed:0, unchanged:0};
  const samples = {added:[], removed:[], changed:[]};
  const record = (kind, item) => {
    counts[kind]++;
    if (samples[kind].length < examples) samples[kind].push(item);
  };
  for (const id of [...new Set([...left.rows.keys(), ...right.rows.keys()])].sort()) {
    const a = left.rows.get(id), b = right.rows.get(id);
    if (!a) record('added', {key:b.key, after:b.values});
    else if (!b) record('removed', {key:a.key, before:a.values});
    else if (!isDeepStrictEqual(a.values, b.values)) record('changed', {key:a.key, before:a.values, after:b.values});
    else counts.unchanged++;
  }
  const output = JSON.stringify({
    base:initial[0], branch:initial[1], schema:'public', table, keys, columns,
    beforeRows:left.rows.size, afterRows:right.rows.size, counts,
    ...(examples ? {samples, examplesPerKind:examples} : {})
  });
  if (Buffer.byteLength(output) > 262144)
    throw Error('Comparison output exceeds 256 KiB. Request fewer examples.');
  return output;
}

function fallbackInvoke({name, arguments:args={}}) {
  validateLegacy(name, args);
  if (!isValidDbPath(db)) throw new Error(dbMissingMessage());
  const deadline = performance.now() + 10000;
  const run = (command, input) => execute(command, input, deadline);
  if (name === 'compare_rows') return compareRows(args, run);
  const command = name==='branches' ? ['branch','list'] :
    name==='schema_diff' ? ['branch','diff',args.branch,...(args.base?['--against',args.base]:[])] :
    ['exec','--read-only','--branch',args.branch,'--command-stdin'];
  const input = name==='tables' ?
    "SELECT table_name FROM information_schema.tables WHERE table_schema='public' AND table_type='BASE TABLE' ORDER BY table_name" : args.sql;
  return run(command, input);
}

let stdoutClosed = false;
process.stdout.on('error', err => {
  if (err?.code === 'EPIPE' || err?.code === 'ERR_STREAM_DESTROYED') {
    stdoutClosed = true;
    return;
  }
  throw err;
});
const send = value => {
  if (stdoutClosed || process.stdout.destroyed || process.stdout.writableEnded) return;
  try {
    process.stdout.write(JSON.stringify(value) + '\n', err => {
      if (err?.code === 'EPIPE' || err?.code === 'ERR_STREAM_DESTROYED') stdoutClosed = true;
    });
  } catch (err) {
    if (err?.code === 'EPIPE' || err?.code === 'ERR_STREAM_DESTROYED') {
      stdoutClosed = true;
      return;
    }
    throw err;
  }
};
const response = value => ({jsonrpc:'2.0', ...value});

async function dispatch(req) {
  if (req?.jsonrpc !== '2.0' || typeof req.method !== 'string') {
    return response({id:null, error:{code:-32600, message:'Invalid request'}});
  }
  const {method, id, params} = req;
  if (id === undefined) {
    if (nativeAvailable && isValidDbPath(db)) bridge.notify(method, params);
    return undefined;
  }
  if (typeof id !== 'string' && !Number.isSafeInteger(id))
    return response({id:null, error:{code:-32600, message:'Invalid request ID'}});

  if (method === 'ping') return response({id, result:{}});

  if (!nativeAvailable || !isValidDbPath(db)) {
    switch (method) {
      case 'initialize':
        return response({id, result:{
          protocolVersion: versions.includes(params?.protocolVersion) ? params.protocolVersion : versions[0],
          serverInfo:{name:'pgarbor', version:'0.3.0'},
          capabilities:{
            tools:{},
            resources:{subscribe:false, listChanged:false},
            prompts:{listChanged:false}
          }
        }});
      case 'resources/list': return response({id, result:{resources:[]}});
      case 'resources/templates/list': return response({id, result:{resourceTemplates:[]}});
      case 'prompts/list': return response({id, result:{prompts:[]}});
      case 'tools/list': return response({id, result:{tools:legacyTools}});
      case 'tools/call':
        try { return response({id, result:{content:[{type:'text', text:fallbackInvoke(params)}]}}); }
        catch (e) { return response({id, result:{isError:true, content:[{type:'text', text:e.message}]}}); }
      default: return response({id, error:{code:-32601, message:'Unknown method'}});
    }
  }

  try {
    if (method === 'initialize') {
      const resp = await bridge.request('initialize', params);
      if (resp.error) return response({id, error:resp.error});
      return response({id, result:resp.result});
    }
    if (method === 'tools/list') {
      const resp = await bridge.request('tools/list', params);
      if (resp.error) return response({id, error:resp.error});
      const nativeList = Array.isArray(resp.result?.tools) ? resp.result.tools : [];
      return response({id, result:{tools:[...nativeList, compareTool]}});
    }
    if (method === 'resources/list' || method === 'resources/templates/list' ||
        method === 'resources/read' || method === 'prompts/list' || method === 'prompts/get') {
      const resp = await bridge.request(method, params);
      if (resp.error) {
        if (resp.error.code === -32601 && method === 'resources/list') return response({id, result:{resources:[]}});
        if (resp.error.code === -32601 && method === 'resources/templates/list') return response({id, result:{resourceTemplates:[]}});
        if (resp.error.code === -32601 && method === 'prompts/list') return response({id, result:{prompts:[]}});
        return response({id, error:resp.error});
      }
      return response({id, result:resp.result});
    }
    if (method === 'tools/call') {
      const name = params?.name;
      const args = params?.arguments ?? {};
      if (name === 'compare_rows') {
        validateLegacy('compare_rows', args);
        if (readOnly) {
          const deadline = performance.now() + 10000;
          const out = compareRows(args, (cmd, input) => execute(cmd, input, deadline));
          return response({id, result:{content:[{type:'text', text:out}]}});
        }
        const out = await compareRowsViaBridge(args);
        return response({id, result:{content:[{type:'text', text:out}]}});
      }
      if (legacySchemaMap.has(name)) {
        validateLegacy(name, args);
        if (name === 'branches') {
          const resp = await bridge.request('tools/call', {name:'pgarbor_branch_list', arguments:{}});
          return resp.error ? response({id, error:resp.error}) : response({id, result:resp.result});
        }
        if (name === 'tables') {
          const sql = "SELECT table_name FROM information_schema.tables WHERE table_schema='public' AND table_type='BASE TABLE' ORDER BY table_name";
          const resp = await bridge.request('tools/call', {name:'pgarbor_query', arguments:{branch:args.branch, sql}});
          return resp.error ? response({id, error:resp.error}) : response({id, result:resp.result});
        }
        if (name === 'schema_diff') {
          if (readOnly) {
            const deadline = performance.now() + 10000;
            const out = execute(['branch','diff',args.branch,...(args.base?['--against',args.base]:[])], undefined, deadline);
            return response({id, result:{content:[{type:'text', text:out}]}});
          }
          if (args.base) {
            const resp = await bridge.request('tools/call', {name:'pgarbor_branch_diff', arguments:{from:args.base, to:args.branch}});
            return resp.error ? response({id, error:resp.error}) : response({id, result:resp.result});
          }
          const status = await callNativeTool('pgarbor_branch_status', {branch:args.branch});
          return response({id, result:{content:[{type:'text', text:JSON.stringify(status.diff_summary ?? {})}]}});
        }
        if (name === 'query') {
          const resp = await bridge.request('tools/call', {name:'pgarbor_query', arguments:{branch:args.branch, sql:args.sql}});
          return resp.error ? response({id, error:resp.error}) : response({id, result:resp.result});
        }
      }
      const resp = await bridge.request('tools/call', params);
      return resp.error ? response({id, error:resp.error}) : response({id, result:resp.result});
    }
    const resp = await bridge.request(method, params);
    return resp.error ? response({id, error:resp.error}) : response({id, result:resp.result});
  } catch (e) {
    if (method === 'tools/call') {
      return response({id, result:{isError:true, content:[{type:'text', text:e.message}]}});
    }
    return response({id, error:{code:-32603, message:e.message}});
  }
}

async function handleLine(line) {
  let req;
  try { req = JSON.parse(line); }
  catch { send(response({id:null, error:{code:-32700, message:'Parse error'}})); return; }
  if (Array.isArray(req) && req.length) {
    const results = [];
    for (const item of req) {
      const res = await dispatch(item);
      if (res) results.push(res);
    }
    if (results.length) send(results);
  } else {
    const result = await dispatch(req);
    if (result) send(result);
  }
}

try {
  let chunks = [];
  let buffered = 0;
  let dropping = false;
  for await (const raw of process.stdin) {
    let chunk = Buffer.isBuffer(raw) ? raw : Buffer.from(raw);
    while (chunk.length > 0) {
      const nl = chunk.indexOf(0x0a);
      if (dropping) {
        if (nl === -1) break;
        dropping = false;
        chunk = chunk.subarray(nl + 1);
        continue;
      }
      if (nl === -1) {
        if (buffered + chunk.length > MAX_STDIN_LINE_BYTES) {
          chunks = [];
          buffered = 0;
          dropping = true;
          send(response({id:null, error:{code:-32600, message:`Request line exceeds maximum size of ${MAX_STDIN_LINE_BYTES} bytes`}}));
          break;
        }
        chunks.push(chunk);
        buffered += chunk.length;
        break;
      }
      const part = chunk.subarray(0, nl);
      if (buffered + part.length > MAX_STDIN_LINE_BYTES) {
        chunks = [];
        buffered = 0;
        send(response({id:null, error:{code:-32600, message:`Request line exceeds maximum size of ${MAX_STDIN_LINE_BYTES} bytes`}}));
      } else {
        chunks.push(part);
        const line = Buffer.concat(chunks, buffered + part.length).toString('utf8');
        chunks = [];
        buffered = 0;
        await handleLine(line);
      }
      chunk = chunk.subarray(nl + 1);
    }
  }
  if (!dropping && buffered > 0) {
    await handleLine(Buffer.concat(chunks, buffered).toString('utf8'));
  }
} finally {
  await bridge.close();
}
