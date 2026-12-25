// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import {spawnSync} from 'node:child_process';
import {homedir} from 'node:os';
import {lstatSync, readFileSync} from 'node:fs';
import {isAbsolute, join} from 'node:path';
import {createInterface} from 'node:readline';

const branch = {type:'string', pattern:'^[A-Za-z0-9_][A-Za-z0-9_./-]{0,127}$'};
const tools = [
  ['branches','List branches in the configured PGArbor file.',{}],
  ['tables','List public tables on a branch.',{branch}],
  ['schema_diff','Show schema changes since a branch fork. Excludes row changes.',{branch}],
  ['query','Run read-only SQL on a branch. Use LIMIT and explicit columns.',{branch,sql:{type:'string',minLength:1,maxLength:16384}}]
].map(([name,description,properties]) => ({
  name,description,annotations:{readOnlyHint:true,openWorldHint:false},
  inputSchema:{type:'object',properties,required:Object.keys(properties),additionalProperties:false}
}));

const config = join(homedir(), '.pgarbor', 'agent-db');
const override = process.env.PGARBOR_AGENT_DB;
function selectedFile() {
  try {
    return override ||
    (lstatSync(config,{throwIfNoEntry:false})?.isFile() && readFileSync(config,'utf8').trimEnd());
  } catch { return undefined; }
}
const db = selectedFile();

function invoke({name,arguments:args={}}) {
  const schema = tools.find(t => t.name===name)?.inputSchema;
  if (!schema || !args || typeof args!=='object' || Array.isArray(args) ||
      Object.keys(args).some(k=>!schema.required.includes(k)) ||
      schema.required.some(k=>typeof args[k]!=='string') ||
      ('branch' in args && !new RegExp(branch.pattern).test(args.branch)) ||
      ('sql' in args && (!args.sql.trim() || args.sql.length>16384 || args.sql.includes('\0'))))
    throw new Error('Invalid tool or arguments. Check tools/list.');
  if (!db || !isAbsolute(db) || !db.endsWith('.pga') || !lstatSync(db,{throwIfNoEntry:false})?.isFile())
    throw new Error('Set ' + (override ? 'PGARBOR_AGENT_DB' : '~/.pgarbor/agent-db') + ' to the absolute path of one regular .pga file and restart the host.');
  const command = name==='branches' ? ['branch','list'] :
    name==='schema_diff' ? ['branch','diff',args.branch] :
    ['exec','--read-only','--branch',args.branch,'--command-stdin'];
  const input = name==='tables' ?
    "SELECT table_name FROM information_schema.tables WHERE table_schema='public' AND table_type='BASE TABLE' ORDER BY table_name" : args.sql;
  const result = spawnSync(process.env.PGARBOR_BIN || 'pgarbor',['--json',...command,'--db',db],
    {input,encoding:'utf8',timeout:10000,killSignal:'SIGKILL',maxBuffer:262144});
  if (result.error) throw new Error(result.error.code==='ENOENT' ? 'Install pgarbor on PATH.' :
    'CLI failed or exceeded 10 seconds or 256 KiB. Narrow the query.');
  if (result.status!==0) throw new Error(result.stderr.trim() || 'PGArbor failed.');
  return result.stdout.trim(); // Keep int8 and numeric values as emitted by the CLI.
}

const versions=['2025-11-25','2025-06-18','2025-03-26','2024-11-05'];
const send = value => process.stdout.write(JSON.stringify(value)+'\n');
const response = value => ({jsonrpc:'2.0',...value});
for await (const line of createInterface({input:process.stdin})) {
  let req;
  try { req=JSON.parse(line); }
  catch { send(response({id:null,error:{code:-32700,message:'Parse error'}})); continue; }
  if (Array.isArray(req) && req.length) {
    const results=req.map(dispatch).filter(Boolean);
    if (results.length) send(results);
  } else {
    const result=dispatch(req);
    if (result) send(result);
  }
}

function dispatch(req) {
  if (req?.jsonrpc!=='2.0'||typeof req.method!=='string') {
    return response({id:null,error:{code:-32600,message:'Invalid request'}});
  }
  const {method,id,params}=req;
  if (id===undefined) return;
  if (typeof id!=='string' && !Number.isSafeInteger(id))
    return response({id:null,error:{code:-32600,message:'Invalid request ID'}});
  switch (method) {
    case 'initialize':
      return response({id,result:{protocolVersion:versions.includes(params?.protocolVersion)?params.protocolVersion:versions[0],
        serverInfo:{name:'pgarbor',version:'0.1.2'},capabilities:{tools:{}}}});
    case 'ping': return response({id,result:{}});
    case 'resources/list': return response({id,result:{resources:[]}});
    case 'resources/templates/list': return response({id,result:{resourceTemplates:[]}});
    case 'tools/list': return response({id,result:{tools}});
    case 'tools/call':
      try { return response({id,result:{content:[{type:'text',text:invoke(params)}]}}); }
      catch(e) { return response({id,result:{isError:true,content:[{type:'text',text:e.message}]}}); }
    default: return response({id,error:{code:-32601,message:'Unknown method'}});
  }
}
