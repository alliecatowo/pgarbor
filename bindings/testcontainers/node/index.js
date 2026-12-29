'use strict';
// Zero-dependency Testcontainers-style wrapper for PGArbor's drop-in Postgres container.
const { execFile: nodeExecFile } = require('node:child_process');
const net = require('node:net');

const DEFAULT_IMAGE = process.env.PGARBOR_CONTAINER_IMAGE || 'ghcr.io/alliecatowo/pgarbor-postgres-dropin:latest';
const DEFAULT_PGDATA = '/var/lib/postgresql/data';

let ephemeralSeq = 0;

function nextEphemeralName(prefix = 'ephemeral') {
  validateBranchName(prefix);
  ephemeralSeq += 1;
  return `${prefix}-${process.pid}-${Date.now()}-${ephemeralSeq}`;
}

function validateBranchName(name) {
  if (typeof name !== 'string' || name.length === 0 || name.startsWith('-')) {
    throw new Error(`Invalid branch name: ${JSON.stringify(name)}`);
  }
  for (let i = 0; i < name.length; i += 1) {
    const code = name.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) {
      throw new Error(`Branch name contains control characters: ${JSON.stringify(name)}`);
    }
  }
}

function validateDbName(name) {
  if (
    typeof name !== 'string' ||
    name.length === 0 ||
    name.startsWith('-') ||
    name.includes('..') ||
    name.includes('/') ||
    name.includes('\\')
  ) {
    throw new Error(`Invalid dbname: ${JSON.stringify(name)}`);
  }
  for (let i = 0; i < name.length; i += 1) {
    const code = name.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) {
      throw new Error(`Invalid dbname: ${JSON.stringify(name)}`);
    }
  }
}

function parseDockerPort(output) {
  for (const rawLine of String(output).split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    const match = line.match(/:(\d+)$/);
    if (match) return Number(match[1]);
  }
  throw new Error(`Could not parse mapped port from docker port output: ${JSON.stringify(output)}`);
}

function defaultExecFile(bin, args, opts) {
  return new Promise((resolve, reject) => {
    nodeExecFile(bin, args, opts, (err, stdout, stderr) => {
      if (err) {
        err.stdout = stdout;
        err.stderr = stderr;
        reject(err);
        return;
      }
      resolve({ stdout: String(stdout || ''), stderr: String(stderr || '') });
    });
  });
}

function formatHostSpec(host) {
  return host.includes(':') && !(host.startsWith('[') && host.endsWith(']')) ? `[${host}]` : host;
}

function defaultProbeTcp(host, port, timeoutMs) {
  const probeHost = host.startsWith('[') && host.endsWith(']') ? host.slice(1, -1) : host;
  return new Promise((resolve) => {
    const socket = net.createConnection({ host: probeHost, port });
    let settled = false;
    const finish = (ok) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      resolve(ok);
    };
    socket.setTimeout(timeoutMs);
    socket.once('connect', () => finish(true));
    socket.once('timeout', () => finish(false));
    socket.once('error', () => finish(false));
  });
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

class PGArborContainer {
  constructor(options = {}) {
    this.image = options.image || DEFAULT_IMAGE;
    this.port = options.port ?? 5432;
    this.username = options.username || 'postgres';
    this.password = options.password ?? null;
    this.dbname = options.dbname ?? 'postgres';
    validateDbName(this.dbname);
    this.branch = options.branch || 'main';
    validateBranchName(this.branch);
    this.autoBranch = options.autoBranch ?? true;
    this.host = options.host || '127.0.0.1';
    this.hostPort = options.hostPort ?? null;
    this.pgdata = options.pgdata || DEFAULT_PGDATA;
    this.dockerBin = options.dockerBin || 'docker';
    this.startupTimeoutMs = options.startupTimeoutMs ?? 10000;
    this.pollIntervalMs = options.pollIntervalMs ?? 15;
    this.extraEnv = { ...(options.extraEnv || {}) };
    this.extraArgs = [...(options.extraArgs || [])];
    this.name = options.name || null;
    this.remove = options.remove ?? true;
    this._execFile = options.execFile || defaultExecFile;
    this._probeTcp = options.probeTcp || defaultProbeTcp;
    this.containerId = null;
    this.mappedPort = null;
  }

  _dbFilePath() {
    return `${this.pgdata.replace(/\/+$/, '')}/${this.dbname}.pga`;
  }

  async _runDocker(args, extraEnv = {}) {
    return this._execFile(this.dockerBin, args, {
      env: { ...process.env, ...extraEnv },
      encoding: 'utf8',
    });
  }

  _buildRunCommand() {
    const args = ['run', '-d'];
    if (this.remove) args.push('--rm');
    if (this.name) args.push('--name', this.name);

    const hostSpec = formatHostSpec(this.host);
    const publish = this.hostPort
      ? `${hostSpec}:${this.hostPort}:${this.port}`
      : `${hostSpec}::${this.port}`;
    args.push('-p', publish);

    const env = {
      POSTGRES_USER: this.username,
      POSTGRES_DB: this.dbname,
      PGDATA: this.pgdata,
      PGPORT: String(this.port),
    };
    args.push('-e', 'POSTGRES_USER', '-e', 'POSTGRES_DB', '-e', 'PGDATA', '-e', 'PGPORT');

    if (this.password !== null) {
      // Pass only the env key on argv so the password stays out of process listings.
      args.push('-e', 'POSTGRES_PASSWORD');
      env.POSTGRES_PASSWORD = this.password;
    } else {
      args.push('-e', 'POSTGRES_HOST_AUTH_METHOD');
      env.POSTGRES_HOST_AUTH_METHOD = 'trust';
    }

    for (const [k, v] of Object.entries(this.extraEnv)) {
      args.push('-e', k);
      env[k] = String(v);
    }

    args.push(...this.extraArgs, this.image, '-c', 'listen_addresses=*');
    if (this.autoBranch) args.push('--branch-routing', '--auto-branch');
    return { args, env };
  }

  async start() {
    if (this.containerId !== null) return this;
    const { args, env } = this._buildRunCommand();
    const res = await this._runDocker(args, env);
    const cid = res.stdout.trim();
    if (!cid) throw new Error('docker run did not return a container ID');
    this.containerId = cid;
    try {
      if (this.hostPort !== null) {
        this.mappedPort = this.hostPort;
      } else {
        const portRes = await this._runDocker(['port', cid, `${this.port}/tcp`]);
        this.mappedPort = parseDockerPort(portRes.stdout);
      }
      await this.waitUntilReady();
    } catch (err) {
      await this.stop();
      throw err;
    }
    return this;
  }

  async waitUntilReady() {
    if (this.containerId === null || this.mappedPort === null) {
      throw new Error('Container is not started');
    }
    const deadline = Date.now() + this.startupTimeoutMs;
    let interval = this.pollIntervalMs;
    while (true) {
      const remaining = deadline - Date.now();
      const ok = await this._probeTcp(this.host, this.mappedPort, Math.min(250, Math.max(50, remaining)));
      if (ok) return;
      if (remaining <= 0) {
        let tail = '';
        try {
          const logs = await this._runDocker(['logs', '--tail', '40', this.containerId]);
          tail = (logs.stderr || logs.stdout || '').trim();
        } catch (_) {
          // Best-effort log collection.
        }
        const suffix = tail ? `\n${tail}` : '';
        throw new Error(
          `PGArbor container ${this.containerId.slice(0, 12)} did not become ready on ${this.host}:${this.mappedPort} within ${this.startupTimeoutMs}ms${suffix}`,
        );
      }
      await sleep(Math.min(interval, Math.max(0, remaining)));
      interval = Math.min(interval * 1.5, 100);
    }
  }

  async stop() {
    const cid = this.containerId;
    if (cid === null) return;
    this.containerId = null;
    this.mappedPort = null;
    try {
      await this._runDocker(['stop', '-t', '5', cid]);
    } catch (_) {
      // Ignore already-stopped container errors.
    }
    if (!this.remove) {
      try {
        await this._runDocker(['rm', '-f', cid]);
      } catch (_) {
        // Ignore already-removed container errors.
      }
    }
  }

  getHost() { return this.host; }
  getContainerId() { return this.containerId; }
  getPort() {
    if (this.mappedPort === null) throw new Error('Container is not started');
    return this.mappedPort;
  }

  getConnectionUrl(optionsOrBranch = {}) {
    const opts = typeof optionsOrBranch === 'string' ? { branch: optionsOrBranch } : (optionsOrBranch || {});
    const port = this.getPort();
    const scheme = opts.scheme || 'postgresql';
    const user = encodeURIComponent(this.username);
    const auth = this.password !== null ? `${user}:${encodeURIComponent(this.password)}` : user;
    const branch = opts.branch ?? this.branch;
    let dbPart = encodeURIComponent(this.dbname);
    if (branch && branch !== 'main') {
      validateBranchName(branch);
      dbPart = `${dbPart}%40${encodeURIComponent(branch)}`;
    }
    const hostSpec = formatHostSpec(this.host);
    let url = `${scheme}://${auth}@${hostSpec}:${port}/${dbPart}`;
    if (opts.query && Object.keys(opts.query).length > 0) {
      url += `?${new URLSearchParams(opts.query).toString()}`;
    }
    return url;
  }

  async createBranch(name, options = {}) {
    if (this.containerId === null) throw new Error('Container is not started');
    validateBranchName(name);
    const from = options.from || this.branch;
    validateBranchName(from);
    await this._runDocker([
      'exec',
      this.containerId,
      'pgarbor',
      'branch',
      'create',
      name,
      `--from=${from}`,
      '--db',
      this._dbFilePath(),
    ]);
    return this.getConnectionUrl({ branch: name });
  }

  async deleteBranch(name) {
    if (this.containerId === null) throw new Error('Container is not started');
    validateBranchName(name);
    await this._runDocker([
      'exec',
      this.containerId,
      'pgarbor',
      'branch',
      'delete',
      name,
      '--yes',
      '--db',
      this._dbFilePath(),
    ]);
  }

  async withEphemeralBranch(fn, options = {}) {
    const name = nextEphemeralName(options.prefix || 'ephemeral');
    const url = await this.createBranch(name, { from: options.from });
    let hasError = false;
    try {
      return await fn(url, name);
    } catch (err) {
      hasError = true;
      throw err;
    } finally {
      try {
        await this.deleteBranch(name);
      } catch (cleanupErr) {
        if (!hasError) {
          throw cleanupErr;
        }
      }
    }
  }
}

if (typeof Symbol.asyncDispose === 'symbol') {
  PGArborContainer.prototype[Symbol.asyncDispose] = function asyncDispose() {
    return this.stop();
  };
}

module.exports = { PGArborContainer, DEFAULT_IMAGE, parseDockerPort, defaultProbeTcp };
