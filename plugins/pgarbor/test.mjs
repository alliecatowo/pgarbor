import {checkComparisons} from './compare-test.mjs';
import {execFileSync} from 'node:child_process';
import {mkdirSync,mkdtempSync,rmSync,writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import assert from 'node:assert/strict';

const dir=mkdtempSync(join(tmpdir(),'pgarbor-agent-'));
const db=join(dir,'test.pga');
const serverPath=fileURLToPath(new URL('server.mjs',import.meta.url));
const cli=(...args)=>execFileSync(process.env.PGARBOR_BIN||'pgarbor',args);
try {
  cli('init',db);
  // Force both native pipe pressure and an early stdin close without touching the database.
  const stub=join(dir,'fixture.cjs');
  writeFileSync(stub,[
    '#!/usr/bin/env node',
    "if(process.argv.includes('--help'))process.exit(0);",
    "if(process.env.EARLY_CLOSE){require('node:fs').closeSync(0);setTimeout(()=>process.exit(1),500);}",
    "else require('node:readline').createInterface({input:process.stdin}).on('line',line=>{",
    " process.stderr.write('diagnostic'.repeat(200000),()=>console.log(JSON.stringify({id:JSON.parse(line).id,result:{ready:true}})));",
    "});"
  ].join('\n'),{mode:0o755});
  for(const early of ['', '1']){
    const requests=[
      {jsonrpc:'2.0',method:'initialize',id:1,params:{padding:'a'.repeat(1500000)}},
      {jsonrpc:'2.0',method:'ping',id:2}
    ];
    const lines=execFileSync(process.execPath,[serverPath],{
      input:requests.map(r=>JSON.stringify(r)).join('\n')+'\n',encoding:'utf8',timeout:8000,
      env:{...process.env,PGARBOR_BIN:stub,PGARBOR_AGENT_DB:db,EARLY_CLOSE:early}
    }).trim().split('\n').map(s=>JSON.parse(s));
    if(early)assert.equal(lines[0].error.code,-32603);
    else assert.equal(lines[0].result.ready,true);
    assert.deepEqual(lines[1],{jsonrpc:'2.0',id:2,result:{}});
  }
  console.log('MCP diagnostic pressure and early pipe closure passed');
  cli('exec',db,'-c','CREATE TABLE trees(id int); INSERT INTO trees VALUES(42)');
  cli('branch','create','preview','--db',db);
  const call=(name,args={})=>['tools/call',{name,arguments:args}];
  const query=sql=>call('query',{branch:'main',sql});
  const input=[
    ['initialize',{protocolVersion:'2025-11-25'}],
    ['tools/list'],
    call('branches'),
    call('tables',{branch:'main'}),
    call('schema_diff',{branch:'preview'}),
    query('DELETE FROM trees'),
    query('SELECT id FROM trees'),
    call('branches',{db:'elsewhere'}),
    call('tables',{branch:'--help'}),
    ['resources/list'],
    ['resources/templates/list'],
    ['prompts/list'],
  ].map(([method,params],id)=>JSON.stringify({jsonrpc:'2.0',method,id,params})).join('\n')+'\n';
  mkdirSync(join(dir,'.pgarbor'));
  writeFileSync(join(dir,'.pgarbor','agent-db'),db+'\n');

  const batch = [{method:'ping',id:1},{method:'ping',id:{}},{method:'notifications/initialized'},{method:'notifications/cancelled',params:{requestId:99}},{method:'tools/list',id:2}];
  const replies=execFileSync(process.execPath,[serverPath],
    {input:JSON.stringify(batch.map(req=>({jsonrpc:'2.0',...req})))+'\n',encoding:'utf8',
     env:{...process.env,HOME:dir,USERPROFILE:dir,PGARBOR_AGENT_DB:''}});
  assert.deepEqual(JSON.parse(replies).map(r=>r.id),[1,null,2]);
  assert.equal(JSON.parse(replies)[1].error.code,-32600);

  const result=execFileSync(process.execPath,[serverPath],
    {input,encoding:'utf8',env:{...process.env,HOME:dir,USERPROFILE:dir,PGARBOR_AGENT_DB:''}}).trim().split('\n').map(x=>JSON.parse(x).result);

  assert.equal(result[0].protocolVersion,'2025-11-25');
  assert.ok(result[0].capabilities.tools);
  assert.ok(result[0].capabilities.resources);
  assert.ok(result[0].capabilities.prompts);

  const tools=result[1].tools;
  assert.equal(tools.length,14,'expected 13 native tools + compare_rows');
  for (const t of tools) {
    assert.equal(typeof t.annotations?.readOnlyHint,'boolean',`missing readOnlyHint on ${t.name}`);
    assert.equal(typeof t.annotations?.openWorldHint,'boolean',`missing openWorldHint on ${t.name}`);
    assert.equal(typeof t.annotations?.destructiveHint,'boolean',`missing destructiveHint on ${t.name}`);
    assert.equal(typeof t.annotations?.idempotentHint,'boolean',`missing idempotentHint on ${t.name}`);
  }
  const names=tools.map(t=>t.name);
  for (const expected of [
    'pgarbor_query','pgarbor_schema','pgarbor_explain','pgarbor_branch_list',
    'pgarbor_branch_create','pgarbor_branch_diff','pgarbor_branch_reset',
    'pgarbor_vector_search','pgarbor_branch_ephemeral_query',
    'pgarbor_migration_dry_run','pgarbor_branch_undo','pgarbor_branch_delete',
    'pgarbor_branch_status','compare_rows'
  ]) assert.ok(names.includes(expected),`missing tool ${expected}`);

  for(const i of [2,3,4,6]) assert.ok(!result[i].isError,result[i].content[0].text);
  assert.match(result[2].content[0].text,/preview/);
  assert.match(result[3].content[0].text,/trees/);
  assert.match(result[6].content[0].text,/42/);
  for(const i of [5,7,8]) assert.equal(result[i].isError,true);

  assert.ok(result[9].resources.some(r=>r.uri==='pgarbor://status'));
  assert.ok(result[9].resources.some(r=>r.uri==='pgarbor://branches'));
  assert.ok(result[9].resources.some(r=>r.uri==='pgarbor://schema/main'));
  assert.equal(result[10].resourceTemplates.length,3);
  const promptNames=result[11].prompts.map(p=>p.name);
  assert.deepEqual(promptNames,['safe-migration','debug-slow-query','review-branch-diff','semantic-search']);

  // Protocol negotiation with 2025-06-18 and explicit PGARBOR_AGENT_READONLY=1.
  const roInput=[
    ['initialize',{protocolVersion:'2025-06-18'}],
    call('pgarbor_query',{branch:'preview',sql:'INSERT INTO trees VALUES(99)'})
  ].map(([method,params],id)=>JSON.stringify({jsonrpc:'2.0',method,id,params})).join('\n')+'\n';
  const roRes=execFileSync(process.execPath,[serverPath],
    {input:roInput,encoding:'utf8',env:{...process.env,PGARBOR_AGENT_DB:db,PGARBOR_AGENT_MODE:'read-write',PGARBOR_AGENT_READONLY:'1'}}).trim().split('\n').map(x=>JSON.parse(x).result);
  assert.equal(roRes[0].protocolVersion,'2025-06-18');
  assert.equal(roRes[1].isError,true);

  // Read-write bridge mode still blocks writes on protected `main` and allows auto-snapshotted writes on `preview`.
  const rwInput=[
    ['initialize',{protocolVersion:'2025-11-25'}],
    call('pgarbor_query',{branch:'main',sql:'INSERT INTO trees VALUES(77)'}),
    call('pgarbor_query',{branch:'preview',sql:'INSERT INTO trees VALUES(77)'}),
    call('compare_rows',{base:'main',branch:'preview',table:'trees',keys:['id'],columns:[]}),
  ].map(([method,params],id)=>JSON.stringify({jsonrpc:'2.0',method,id,params})).join('\n')+'\n';
  const rwRes=execFileSync(process.execPath,[serverPath],
    {input:rwInput,encoding:'utf8',env:{...process.env,PGARBOR_AGENT_DB:db,PGARBOR_AGENT_MODE:'read-write',PGARBOR_AGENT_READONLY:''}}).trim().split('\n').map(x=>JSON.parse(x).result);
  assert.equal(rwRes[1].isError,true,'protected main write must be refused');
  assert.match(rwRes[1].content[0].text,/protected/);
  assert.ok(!rwRes[2].isError,rwRes[2].content[0].text);
  assert.match(rwRes[2].content[0].text,/mcp-before-/);
  assert.equal(rwRes[3].isError,true,'empty columns rejected');

  checkComparisons(db,cli);
} finally { rmSync(dir,{recursive:true,force:true}); }
