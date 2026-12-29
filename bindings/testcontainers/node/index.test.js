'use strict';
const assert = require('node:assert/strict');
const { test } = require('node:test');
const net = require('node:net');
const { PGArborContainer, DEFAULT_IMAGE, parseDockerPort, defaultProbeTcp } = require('./index');

function createFakeDocker(portOutput = '0.0.0.0:54321\n[::]:54321\n') {
  const calls = [];
  const execFile = async (bin, args, opts) => {
    calls.push({ bin, args: [...args], env: { ...(opts && opts.env) } });
    const sub = args[0];
    if (sub === 'run') return { stdout: 'deadbeef01234567\n', stderr: '' };
    if (sub === 'port') return { stdout: portOutput, stderr: '' };
    if (sub === 'logs') return { stdout: '', stderr: 'container crash detail' };
    return { stdout: '', stderr: '' };
  };
  return { calls, execFile };
}

test('parseDockerPort parses IPv4 and IPv6 outputs', () => {
  assert.equal(parseDockerPort('0.0.0.0:55432\n'), 55432);
  assert.equal(parseDockerPort('[::]:49152\n'), 49152);
  assert.throws(() => parseDockerPort('invalid\n'));
});

test('start builds secure run args, exposes routed URL, and stops cleanly', async () => {
  const docker = createFakeDocker();
  const pg = new PGArborContainer({
    password: 'pw/with@chars',
    dbname: 'app',
    execFile: docker.execFile,
    probeTcp: async () => true,
  });

  await pg.start();
  assert.equal(pg.getHost(), '127.0.0.1');
  assert.equal(pg.getPort(), 54321);
  assert.equal(pg.getConnectionUrl(), 'postgresql://postgres:pw%2Fwith%40chars@127.0.0.1:54321/app');
  assert.equal(
    pg.getConnectionUrl({ branch: 'feat/api', query: { sslmode: 'disable' } }),
    'postgresql://postgres:pw%2Fwith%40chars@127.0.0.1:54321/app%40feat%2Fapi?sslmode=disable',
  );

  const runCall = docker.calls[0];
  assert.equal(runCall.bin, 'docker');
  assert.ok(runCall.args.includes(DEFAULT_IMAGE));
  assert.ok(runCall.args.includes('--rm'));
  assert.ok(runCall.args.includes('--branch-routing'));
  assert.ok(runCall.args.includes('--auto-branch'));
  assert.ok(!runCall.args.join(' ').includes('pw/with@chars'));
  assert.equal(runCall.env.POSTGRES_PASSWORD, 'pw/with@chars');

  await pg.stop();
  const stopCall = docker.calls[docker.calls.length - 1];
  assert.deepEqual(stopCall.args, ['stop', '-t', '5', 'deadbeef01234567']);
});

test('withEphemeralBranch always deletes branch on error', async () => {
  const docker = createFakeDocker();
  const pg = new PGArborContainer({
    execFile: docker.execFile,
    probeTcp: async () => true,
  });
  await pg.start();

  let seenName = '';
  await assert.rejects(
    pg.withEphemeralBranch(async (url, name) => {
      seenName = name;
      assert.ok(name.startsWith('spec-'));
      assert.ok(url.includes(`%40${name}`));
      throw new Error('test failure');
    }, { prefix: 'spec' }),
    /test failure/,
  );
  await pg.stop();

  const execCalls = docker.calls.filter((c) => c.args[0] === 'exec');
  assert.equal(execCalls.length, 2);
  assert.deepEqual(execCalls[0].args.slice(2, 6), ['pgarbor', 'branch', 'create', seenName]);
  assert.deepEqual(execCalls[1].args.slice(2, 6), ['pgarbor', 'branch', 'delete', seenName]);
  assert.ok(execCalls[1].args.includes('--yes'));
});

test('invalid branch names and readiness timeouts fail cleanly', async () => {
  const docker = createFakeDocker();
  const pg = new PGArborContainer({
    execFile: docker.execFile,
    probeTcp: async () => false,
    startupTimeoutMs: 40,
    pollIntervalMs: 10,
  });
  await assert.rejects(pg.start(), /did not become ready[\s\S]*container crash detail/);
  assert.equal(pg.getContainerId(), null);
  assert.ok(docker.calls.some((c) => c.args[0] === 'stop'));

  const okPg = new PGArborContainer({
    execFile: createFakeDocker().execFile,
    probeTcp: async () => true,
  });
  await okPg.start();
  await assert.rejects(okPg.createBranch('-bad'), /Invalid branch name/);
  await assert.rejects(okPg.deleteBranch(''), /Invalid branch name/);
  await assert.rejects(okPg.withEphemeralBranch(async () => {}, { prefix: '-bad' }), /Invalid branch name/);
  for (const bad of ['', '-bad', '..', 'a/../b', 'a/b', 'a\\b', 'bad\x00name']) {
    assert.throws(() => new PGArborContainer({ dbname: bad }), /Invalid dbname/);
  }
  await okPg.stop();
});

test('withEphemeralBranch preserves user error when deleteBranch fails', async () => {
  const base = createFakeDocker();
  const execFile = async (bin, args, opts) => {
    if (args[0] === 'exec' && args[3] === 'branch' && args[4] === 'delete') {
      throw new Error('delete failed');
    }
    return base.execFile(bin, args, opts);
  };
  const pg = new PGArborContainer({ execFile, probeTcp: async () => true });
  await pg.start();

  await assert.rejects(
    pg.withEphemeralBranch(async () => {
      throw new Error('user boom');
    }),
    /user boom/,
  );
  await assert.rejects(
    pg.withEphemeralBranch(async () => 'ok'),
    /delete failed/,
  );
  await pg.stop();
});

test('IPv6 hosts are bracketed in -p publish spec and connection URLs', async () => {
  const docker = createFakeDocker();
  const pg = new PGArborContainer({
    host: '::1',
    hostPort: 15432,
    execFile: docker.execFile,
    probeTcp: async () => true,
  });
  await pg.start();
  const runCall = docker.calls[0];
  const pIdx = runCall.args.indexOf('-p');
  assert.equal(runCall.args[pIdx + 1], '[::1]:15432:5432');
  assert.equal(pg.getConnectionUrl(), 'postgresql://postgres@[::1]:15432/postgres');
  await pg.stop();

  const docker2 = createFakeDocker();
  const pg2 = new PGArborContainer({
    host: '::1',
    execFile: docker2.execFile,
    probeTcp: async () => true,
  });
  await pg2.start();
  const pIdx2 = docker2.calls[0].args.indexOf('-p');
  assert.equal(docker2.calls[0].args[pIdx2 + 1], '[::1]::5432');
  assert.equal(pg2.getConnectionUrl(), 'postgresql://postgres@[::1]:54321/postgres');
  await pg2.stop();
});

test('pre-bracketed IPv6 host keeps single brackets in URLs and strips brackets for TCP probes', async () => {
  const docker = createFakeDocker();
  const seenProbeHosts = [];
  const pg = new PGArborContainer({
    host: '[::1]',
    hostPort: 15432,
    execFile: docker.execFile,
    probeTcp: async (host) => {
      seenProbeHosts.push(host);
      return true;
    },
  });
  await pg.start();
  const pIdx = docker.calls[0].args.indexOf('-p');
  assert.equal(docker.calls[0].args[pIdx + 1], '[::1]:15432:5432');
  assert.equal(pg.getConnectionUrl(), 'postgresql://postgres@[::1]:15432/postgres');
  assert.deepEqual(seenProbeHosts, ['[::1]']);
  await pg.stop();

  const origCreateConnection = net.createConnection;
  let capturedOpts = null;
  net.createConnection = (opts) => {
    capturedOpts = opts;
    return {
      setTimeout() {},
      once(ev, cb) {
        if (ev === 'connect') setImmediate(cb);
      },
      destroy() {},
    };
  };
  try {
    const ok = await defaultProbeTcp('[::1]', 15432, 200);
    assert.equal(ok, true);
    assert.deepEqual(capturedOpts, { host: '::1', port: 15432 });
  } finally {
    net.createConnection = origCreateConnection;
  }
});
