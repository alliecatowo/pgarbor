import {checkComparisons} from './compare-test.mjs';
import {execFileSync} from 'node:child_process';
import {mkdirSync,mkdtempSync,rmSync,writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import assert from 'node:assert/strict';

const dir=mkdtempSync(join(tmpdir(),'pgarbor-agent-'));
const db=join(dir,'test.pga');
const cli=(...args)=>execFileSync(process.env.PGARBOR_BIN||'pgarbor',args);
try {
  cli('init',db);
  cli('exec',db,'-c','CREATE TABLE trees(id int); INSERT INTO trees VALUES(42)');
  cli('branch','create','preview','--db',db);
  const call=(name,args={})=>['tools/call',{name,arguments:args}];
  const query=sql=>call('query',{branch:'main',sql});
  const input=[['initialize',{protocolVersion:'2025-06-18'}],['tools/list'],call('branches'),
    call('tables',{branch:'main'}),call('schema_diff',{branch:'preview'}),
    query('DELETE FROM trees'),query('SELECT id FROM trees'),call('branches',{db:'elsewhere'}),
    call('tables',{branch:'--help'})].map(([method,params],id)=>JSON.stringify({jsonrpc:'2.0',method,id,params})).join('\n')+'\n';
  mkdirSync(join(dir,'.pgarbor'));
  writeFileSync(join(dir,'.pgarbor','agent-db'),db+'\n');
  const batch = [{method:'ping',id:1},{method:'ping',id:{}},{method:'notifications/initialized'},{method:'tools/list',id:2}];
  const replies=execFileSync(process.execPath,[fileURLToPath(new URL('server.mjs',import.meta.url))],
    {input:JSON.stringify(batch.map(req=>({jsonrpc:'2.0',...req})))+'\n',encoding:'utf8',
     env:{...process.env,HOME:dir,USERPROFILE:dir,PGARBOR_AGENT_DB:''}});
  assert.deepEqual(JSON.parse(replies).map(r=>r.id),[1,null,2]);
  assert.equal(JSON.parse(replies)[1].error.code,-32600);
  const result=execFileSync(process.execPath,[fileURLToPath(new URL('server.mjs',import.meta.url))],
    {input,encoding:'utf8',env:{...process.env,HOME:dir,USERPROFILE:dir,PGARBOR_AGENT_DB:''}}).trim().split('\n').map(x=>JSON.parse(x).result);
  assert.equal(result[0].protocolVersion,'2025-06-18');
  assert.equal(result[1].tools.length,5);
  for(const i of [2,3,4,6]) assert.ok(!result[i].isError,result[i].content[0].text);
  assert.match(result[2].content[0].text,/preview/);
  assert.match(result[3].content[0].text,/trees/);
  assert.match(result[6].content[0].text,/42/);
  for(const i of [5,7,8]) assert.equal(result[i].isError,true);
  checkComparisons(db,cli);
} finally { rmSync(dir,{recursive:true,force:true}); }
