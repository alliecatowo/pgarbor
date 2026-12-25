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
const db = process.env.PGARBOR_AGENT_DB ||
    (lstatSync(config,{throwIfNoEntry:false})?.isFile() && readFileSync(config,'utf8').trimEnd());

function invoke({name,arguments:args={}}) {
  const schema = tools.find(t => t.name===name)?.inputSchema;
  if (!schema || !args || typeof args!=='object' || Array.isArray(args) ||
      Object.keys(args).some(k=>!schema.required.includes(k)) ||
      schema.required.some(k=>typeof args[k]!=='string') ||
      ('branch' in args && !new RegExp(branch.pattern).test(args.branch)) ||
      ('sql' in args && (!args.sql.trim() || args.sql.length>16384 || args.sql.includes('\0'))))
    throw new Error('Invalid tool or arguments. Check tools/list.');
  if (!db || !isAbsolute(db) || !db.endsWith('.pga') || !lstatSync(db,{throwIfNoEntry:false})?.isFile())
    throw new Error('Set ~/.pgarbor/agent-db to the absolute path of one regular .pga file and restart the host.');
  const command = name==='branches' ? ['branch','list'] :
    name==='schema_diff' ? ['branch','diff',args.branch] :
    ['exec','--read-only','--branch',args.branch,'--command-stdin'];
  const input = name==='tables' ?
    "SELECT table_name FROM information_schema.tables WHERE table_schema='public' ORDER BY table_name" : args.sql;
  const result = spawnSync(process.env.PGARBOR_BIN || 'pgarbor',['--json',...command,'--db',db],
    {input,encoding:'utf8',timeout:10000,killSignal:'SIGKILL',maxBuffer:262144});
  if (result.error) throw new Error(result.error.code==='ENOENT' ? 'Install pgarbor on PATH.' :
    'CLI failed or exceeded 10 seconds or 256 KiB. Narrow the query.');
  if (result.status!==0) throw new Error(result.stderr.trim() || 'PGArbor failed.');
  return result.stdout.trim(); // Keep int8 and numeric values as emitted by the CLI.
}

const versions=['2025-11-25','2025-06-18','2025-03-26','2024-11-05'];
const send = value => process.stdout.write(JSON.stringify({jsonrpc:'2.0',...value})+'\n');
for await (const line of createInterface({input:process.stdin})) {
  let req;
  try { req=JSON.parse(line); }
  catch { send({id:null,error:{code:-32700,message:'Parse error'}}); continue; }
  if (req?.jsonrpc!=='2.0'||typeof req.method!=='string') {
    send({id:null,error:{code:-32600,message:'Invalid request'}}); continue;
  }
  const {method,id,params}=req;
  if (id===undefined) continue;
  switch (method) {
    case 'initialize':
      send({id,result:{protocolVersion:versions.includes(params?.protocolVersion)?params.protocolVersion:versions[0],
        serverInfo:{name:'pgarbor',version:'0.1.1'},capabilities:{tools:{}}}}); break;
    case 'ping': send({id,result:{}}); break;
    case 'resources/list': send({id,result:{resources:[]}}); break;
    case 'resources/templates/list': send({id,result:{resourceTemplates:[]}}); break;
    case 'tools/list': send({id,result:{tools}}); break;
    case 'tools/call':
      try { send({id,result:{content:[{type:'text',text:invoke(params)}]}}); }
      catch(e) { send({id,result:{isError:true,content:[{type:'text',text:e.message}]}}); }
      break;
    default: send({id,error:{code:-32601,message:'Unknown method'}});
  }
}
