import {checkComparisons} from './compare-test.mjs';
import {execFileSync,spawn} from 'node:child_process';
import {chmodSync,mkdirSync,mkdtempSync,readFileSync,rmSync,symlinkSync,writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import assert from 'node:assert/strict';

const serverPath=fileURLToPath(new URL('server.mjs',import.meta.url));

async function checkBridgeResilience() {
  const mockDir=mkdtempSync(join(tmpdir(),'pgarbor-bridge-'));
  try {
    const mockDb=join(mockDir,'mock.pga');
    const argsFile=join(mockDir,'args.json');
    writeFileSync(mockDb,'');

    // 1. Mock binary emitting >256 KiB on stderr (exceeds 64 KiB OS pipe buffer) while answering JSON-RPC.
    const noisyBin=join(mockDir,'noisy-mcp.mjs');
    writeFileSync(noisyBin,`#!/usr/bin/env node
import {writeFileSync} from 'node:fs';
import {createInterface} from 'node:readline';
const args = process.argv.slice(2);
if (args[0] === 'mcp' && args[1] === '--help') { process.exit(0); }
writeFileSync(${JSON.stringify(argsFile)}, JSON.stringify(args));
const big = 'E'.repeat(1024);
for await (const line of createInterface({input: process.stdin})) {
  const msg = JSON.parse(line);
  for (let i = 0; i < 300; i++) process.stderr.write(big + '\\n');
  process.stdout.write(JSON.stringify({jsonrpc:'2.0', id: msg.id, result: {ok: true}}) + '\\n');
}
`);
    chmodSync(noisyBin,0o755);

    const noisyOut=execFileSync(process.execPath,[serverPath],{
      input:JSON.stringify({jsonrpc:'2.0', id:1, method:'initialize', params:{protocolVersion:'2025-11-25'}})+'\n',
      encoding:'utf8',
      timeout:10000,
      env:{...process.env, PGARBOR_BIN:noisyBin, PGARBOR_AGENT_DB:mockDb},
    }).trim();
    assert.deepEqual(JSON.parse(noisyOut).result,{ok:true});
    const spawnedArgs=JSON.parse(readFileSync(argsFile,'utf8'));
    const sepIdx=spawnedArgs.indexOf('--');
    assert.ok(sepIdx>0,'expected -- separator before db path');
    assert.equal(spawnedArgs[sepIdx+1],mockDb);

    // 2. Mock binary that immediately closes/exits with stderr noise to trigger EPIPE on stdin write.
    const crashBin=join(mockDir,'crash-mcp.mjs');
    writeFileSync(crashBin,`#!/usr/bin/env node
const args = process.argv.slice(2);
if (args[0] === 'mcp' && args[1] === '--help') { process.exit(0); }
process.stderr.write('boom on startup\\n');
process.exit(42);
`);
    chmodSync(crashBin,0o755);

    const crashOut=execFileSync(process.execPath,[serverPath],{
      input:[
        {jsonrpc:'2.0', id:1, method:'initialize', params:{protocolVersion:'2025-11-25'}},
        {jsonrpc:'2.0', id:2, method:'tools/call', params:{name:'pgarbor_query', arguments:{branch:'main', sql:'SELECT 1'}}},
      ].map(x=>JSON.stringify(x)).join('\n')+'\n',
      encoding:'utf8',
      timeout:10000,
      env:{...process.env, PGARBOR_BIN:crashBin, PGARBOR_AGENT_DB:mockDb},
    }).trim().split('\n').map(x=>JSON.parse(x));
    assert.equal(crashOut.length,2);
    assert.ok(crashOut[0].error || crashOut[0].result?.isError);
    assert.ok(crashOut[1].result?.isError);

    // 3. Parent closing stdout early must not crash server.mjs with unhandled EPIPE.
    const epipeExit=await new Promise((resolve,reject)=>{
      const child=spawn(process.execPath,[serverPath],{
        stdio:['pipe','pipe','pipe'],
        env:{...process.env, PGARBOR_BIN:noisyBin, PGARBOR_AGENT_DB:mockDb},
      });
      let errText='';
      child.stderr.on('data',d=>{ errText+=d.toString('utf8'); });
      child.stdout.destroy();
      child.stdin.write(JSON.stringify({jsonrpc:'2.0', id:1, method:'ping'})+'\n');
      child.stdin.end();
      const timer=setTimeout(()=>{ child.kill('SIGKILL'); reject(new Error('timeout')); },5000);
      child.on('exit',code=>{ clearTimeout(timer); resolve({code, errText}); });
    });
    assert.equal(epipeExit.code,0,`expected clean exit on stdout EPIPE, stderr=${epipeExit.errText}`);

    // 4. Verify --protect= and --audit-log= flags, and SIGKILL escalation when child ignores SIGTERM.
    const termArgsFile=join(mockDir,'term-args.json');
    const termPidFile=join(mockDir,'term.pid');
    const termJs=join(mockDir,'ignore-term.mjs');
    const termBin=join(mockDir,'ignore-term.sh');
    writeFileSync(termJs,`import {appendFileSync,writeFileSync} from 'node:fs';
import {createInterface} from 'node:readline';
const args = process.argv.slice(2);
writeFileSync(${JSON.stringify(termArgsFile)}, JSON.stringify(args));
writeFileSync(${JSON.stringify(termPidFile)}, String(process.pid));
process.on('SIGTERM', () => { appendFileSync(${JSON.stringify(join(mockDir,'sig.log'))}, 'SIGTERM\\n'); });
process.stdin.resume();
for await (const line of createInterface({input: process.stdin})) {
  const msg = JSON.parse(line);
  process.stdout.write(JSON.stringify({jsonrpc:'2.0', id: msg.id, result: {ok: true}}) + '\\n');
}
// Keep alive after stdin closes so server.mjs must escalate SIGTERM -> SIGKILL.
setInterval(() => {}, 1000);
`);
    writeFileSync(termBin,`#!/bin/sh\nif [ "$1" = "mcp" ] && [ "$2" = "--help" ]; then exit 0; fi\nexec ${JSON.stringify(process.execPath)} ${JSON.stringify(termJs)} "$@"\n`);
    chmodSync(termBin,0o755);

    const auditPath=join(mockDir,'audit.jsonl');
    const sigkillResult=await new Promise((resolve,reject)=>{
      const child=spawn(process.execPath,[serverPath],{
        stdio:['pipe','pipe','pipe'],
        env:{...process.env, PGARBOR_BIN:termBin, PGARBOR_AGENT_DB:mockDb, PGARBOR_MCP_PROTECT:'main,prod', PGARBOR_MCP_AUDIT_LOG:auditPath},
      });
      let out='', err='';
      child.stdout.on('data',d=>{
        out+=d.toString('utf8');
        if (out.includes('\n')) child.stdin.end();
      });
      child.stderr.on('data',d=>{ err+=d.toString('utf8'); });
      child.stdin.write(JSON.stringify({jsonrpc:'2.0', id:1, method:'initialize', params:{protocolVersion:'2025-11-25'}})+'\n');
      const timer=setTimeout(()=>{ child.kill('SIGKILL'); reject(new Error('server.mjs did not escalate to SIGKILL')); },15000);
      child.on('exit',code=>{ clearTimeout(timer); resolve({code, out, err}); });
    });
    assert.equal(sigkillResult.code,0,`expected clean exit after SIGKILL escalation, stderr=${sigkillResult.err}`);
    assert.deepEqual(JSON.parse(sigkillResult.out.trim()).result,{ok:true});
    const tArgs=JSON.parse(readFileSync(termArgsFile,'utf8'));
    assert.ok(tArgs.includes('--protect=main') && tArgs.includes('--protect=prod'),`expected --protect= args, got ${tArgs}`);
    assert.ok(tArgs.includes(`--audit-log=${auditPath}`),`expected --audit-log= arg, got ${tArgs}`);
    const sigLog=readFileSync(join(mockDir,'sig.log'),'utf8');
    assert.match(sigLog,/SIGTERM/);
    const stuckPid=Number(readFileSync(termPidFile,'utf8'));
    await new Promise(r=>setTimeout(r,100));
    let stillAlive=true;
    try { process.kill(stuckPid,0); } catch { stillAlive=false; }
    assert.equal(stillAlive,false,`expected SIGKILL to terminate stuck child pid ${stuckPid}`);

    // 5. Respawn isolation: oversized stdout line (>16 MiB) kills child #1; child #2 serves next request cleanly.
    const countFile=join(mockDir,'spawn-count.txt');
    const respawnJs=join(mockDir,'respawn-mcp.mjs');
    const respawnBin=join(mockDir,'respawn-mcp.sh');
    writeFileSync(respawnJs,`import {existsSync,readFileSync,writeFileSync} from 'node:fs';
import {createInterface} from 'node:readline';
const n = existsSync(${JSON.stringify(countFile)}) ? Number(readFileSync(${JSON.stringify(countFile)},'utf8')) + 1 : 1;
writeFileSync(${JSON.stringify(countFile)}, String(n));
for await (const line of createInterface({input: process.stdin})) {
  const msg = JSON.parse(line);
  if (n === 1) {
    process.stderr.write('child1-noise\\n');
    const huge = 'X'.repeat(16 * 1024 * 1024 + 64);
    process.stdout.write(huge + '\\n');
    await new Promise(r => setTimeout(r, 200));
    process.stderr.write('child1-late-exit\\n');
    process.exit(99);
  }
  process.stdout.write(JSON.stringify({jsonrpc:'2.0', id: msg.id, result: {spawn: n}}) + '\\n');
}
`);
    writeFileSync(respawnBin,`#!/bin/sh\nif [ "$1" = "mcp" ] && [ "$2" = "--help" ]; then exit 0; fi\nexec ${JSON.stringify(process.execPath)} ${JSON.stringify(respawnJs)} "$@"\n`);
    chmodSync(respawnBin,0o755);

    const respawnOut=execFileSync(process.execPath,[serverPath],{
      input:[
        {jsonrpc:'2.0', id:1, method:'initialize', params:{protocolVersion:'2025-11-25'}},
        {jsonrpc:'2.0', id:2, method:'initialize', params:{protocolVersion:'2025-11-25'}},
      ].map(x=>JSON.stringify(x)).join('\n')+'\n',
      encoding:'utf8',
      timeout:20000,
      env:{...process.env, PGARBOR_BIN:respawnBin, PGARBOR_AGENT_DB:mockDb},
    }).trim().split('\n').map(x=>JSON.parse(x));
    assert.equal(respawnOut.length,2);
    assert.ok(respawnOut[0].error?.message?.includes('exceeded'),`expected oversized error, got ${JSON.stringify(respawnOut[0])}`);
    assert.deepEqual(respawnOut[1].result,{spawn:2});

    // 6. Oversized ~/.pgarbor/agent-db config (>64 KiB) is ignored safely.
    const bigHome=join(mockDir,'bighome');
    mkdirSync(join(bigHome,'.pgarbor'),{recursive:true});
    writeFileSync(join(bigHome,'.pgarbor','agent-db'),mockDb + '\n' + 'A'.repeat(70000));
    const bigCfgOut=execFileSync(process.execPath,[serverPath],{
      input:JSON.stringify({jsonrpc:'2.0', id:1, method:'tools/call', params:{name:'branches', arguments:{}}})+'\n',
      encoding:'utf8',
      timeout:10000,
      env:{...process.env, HOME:bigHome, USERPROFILE:bigHome, PGARBOR_AGENT_DB:'', PGARBOR_BIN:noisyBin},
    }).trim();
    assert.equal(JSON.parse(bigCfgOut).result?.isError,true);

    // 7. Symlinked ~/.pgarbor/agent-db config is rejected safely.
    const symHome=join(mockDir,'symhome');
    mkdirSync(join(symHome,'.pgarbor'),{recursive:true});
    const realCfg=join(mockDir,'real-agent-db');
    writeFileSync(realCfg,mockDb + '\n');
    symlinkSync(realCfg,join(symHome,'.pgarbor','agent-db'));
    const symCfgOut=execFileSync(process.execPath,[serverPath],{
      input:JSON.stringify({jsonrpc:'2.0', id:1, method:'tools/call', params:{name:'branches', arguments:{}}})+'\n',
      encoding:'utf8',
      timeout:10000,
      env:{...process.env, HOME:symHome, USERPROFILE:symHome, PGARBOR_AGENT_DB:'', PGARBOR_BIN:noisyBin},
    }).trim();
    assert.equal(JSON.parse(symCfgOut).result?.isError,true);

    // 8. EPIPE on child.stdin triggers failAll(err, target), kills stuck child, and respawns cleanly.
    const epipeCount=join(mockDir,'epipe-count.txt');
    const epipePid=join(mockDir,'epipe.pid');
    const epipeJs=join(mockDir,'epipe-mcp.mjs');
    const epipeBin=join(mockDir,'epipe-mcp.sh');
    writeFileSync(epipeJs,`import {closeSync,existsSync,readFileSync,writeFileSync} from 'node:fs';
import {createInterface} from 'node:readline';
const n = existsSync(${JSON.stringify(epipeCount)}) ? Number(readFileSync(${JSON.stringify(epipeCount)},'utf8')) + 1 : 1;
writeFileSync(${JSON.stringify(epipeCount)}, String(n));
if (n === 1) writeFileSync(${JSON.stringify(epipePid)}, String(process.pid));
for await (const line of createInterface({input: process.stdin})) {
  const msg = JSON.parse(line);
  process.stdout.write(JSON.stringify({jsonrpc:'2.0', id: msg.id, result: {spawn: n}}) + '\\n');
  if (n === 1) {
    try { closeSync(0); } catch {}
    setInterval(() => {}, 1000);
    await new Promise(() => {});
  }
}
`);
    writeFileSync(epipeBin,`#!/bin/sh\nif [ "$1" = "mcp" ] && [ "$2" = "--help" ]; then exit 0; fi\nexec ${JSON.stringify(process.execPath)} ${JSON.stringify(epipeJs)} "$@"\n`);
    chmodSync(epipeBin,0o755);
    const epipeResp=await new Promise((resolve,reject)=>{
      const proc=spawn(process.execPath,[serverPath],{
        stdio:['pipe','pipe','pipe'],
        env:{...process.env, PGARBOR_BIN:epipeBin, PGARBOR_AGENT_DB:mockDb},
      });
      const lines=[];
      let buf='';
      proc.stdout.on('data',d=>{
        buf+=d.toString('utf8');
        let idx;
        while ((idx=buf.indexOf('\n'))!==-1) {
          const msg=JSON.parse(buf.slice(0,idx));
          buf=buf.slice(idx+1);
          lines.push(msg);
          if (lines.length===1) {
            setTimeout(()=>proc.stdin.write(JSON.stringify({jsonrpc:'2.0',id:2,method:'initialize',params:{protocolVersion:'2025-11-25'}})+'\n'),100);
          } else if (lines.length===2) {
            proc.stdin.write(JSON.stringify({jsonrpc:'2.0',id:3,method:'initialize',params:{protocolVersion:'2025-11-25'}})+'\n');
          } else {
            proc.stdin.end();
          }
        }
      });
      proc.stdin.write(JSON.stringify({jsonrpc:'2.0',id:1,method:'initialize',params:{protocolVersion:'2025-11-25'}})+'\n');
      const timer=setTimeout(()=>{ proc.kill('SIGKILL'); reject(new Error('epipe respawn timeout, lines='+JSON.stringify(lines))); },10000);
      proc.on('exit',()=>{ clearTimeout(timer); resolve(lines); });
    });
    assert.equal(epipeResp.length,3);
    assert.deepEqual(epipeResp[0].result,{spawn:1});
    assert.ok(epipeResp[1].error,`expected EPIPE error on request 2, got ${JSON.stringify(epipeResp[1])}`);
    assert.deepEqual(epipeResp[2].result,{spawn:2});
    const deadPid=Number(readFileSync(epipePid,'utf8'));
    await new Promise(r=>setTimeout(r,100));
    let epipeAlive=true;
    try { process.kill(deadPid,0); } catch { epipeAlive=false; }
    assert.equal(epipeAlive,false,`expected failAll SIGKILL to terminate child pid ${deadPid}`);
  } finally {
    rmSync(mockDir,{recursive:true,force:true});
  }
}

await checkBridgeResilience();

const dir=mkdtempSync(join(tmpdir(),'pgarbor-agent-'));
const db=join(dir,'test.pga');
const cli=(...args)=>execFileSync(process.env.PGARBOR_BIN||'pgarbor',args);
try {
  cli('init',db);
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
