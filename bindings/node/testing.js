'use strict';
// Framework-agnostic test helpers for node:test, Vitest, and Jest.
const pgarbor = require('./index');

function validatePrefix(prefix) {
  if (typeof prefix !== 'string' || prefix.length === 0 || prefix.startsWith('-')) {
    throw new TypeError(`invalid branch prefix: ${JSON.stringify(prefix)}`);
  }
  for (let i = 0; i < prefix.length; i += 1) {
    const code = prefix.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) {
      throw new TypeError('branch prefix contains control characters');
    }
  }
}

function isConnection(target) {
  return Boolean(target && typeof target === 'object' && typeof target.withEphemeralBranch === 'function');
}

/**
 * Run `fn(branchConn)` on an isolated scratch branch, always cleaning up on return, throw, or rejection.
 * Accepts either an open Connection or a database file path.
 */
function withBranchTest(dbOrPath, fn, opts = {}) {
  if (opts.prefix !== undefined) validatePrefix(opts.prefix);
  if (isConnection(dbOrPath)) {
    return dbOrPath.withEphemeralBranch(fn, opts);
  }
  const conn = pgarbor.connect(dbOrPath, opts);
  const closeParent = () => {
    try { conn.close(); } catch (_) { /* best-effort cleanup */ }
  };
  let result;
  try {
    result = conn.withEphemeralBranch(fn, opts);
  } catch (err) {
    closeParent();
    throw err;
  }
  if (result && typeof result.then === 'function') {
    return result.then(
      (value) => { closeParent(); return value; },
      (err) => { closeParent(); throw err; },
    );
  }
  closeParent();
  return result;
}

/**
 * Create a setup/teardown harness compatible with `node:test`, Vitest, and Jest:
 *   const h = createBranchHarness(file);
 *   beforeEach(h.setup);
 *   afterEach(h.teardown);
 */
function createBranchHarness(fileOrConn, opts = {}) {
  const { from = 'main', prefix = 'ephemeral', keep = false, memory = false } = opts;
  validatePrefix(prefix);
  let parent = null;
  let ownsParent = false;
  let active = null;
  let activeName = null;
  let keepParentOpen = false;
  let seq = 0;

  const setup = () => {
    if (isConnection(fileOrConn)) {
      parent = fileOrConn;
      ownsParent = false;
      keepParentOpen = true;
    } else {
      parent = pgarbor.connect(fileOrConn, opts);
      ownsParent = true;
      // Keep parent open for in-memory databases; closing parent destroys the database.
      keepParentOpen = Boolean(memory);
    }
    seq += 1;
    const name = `${prefix}-${process.pid}-${Date.now()}-${seq}`;
    try {
      parent.createBranch(name, from);
      if (ownsParent && !keepParentOpen) {
        parent.close();
        active = pgarbor.connect(fileOrConn, { ...opts, create: false, branch: name });
        parent = null;
      } else {
        active = parent._openBranchSession(name);
      }
      activeName = name;
      return active;
    } catch (err) {
      if (active) {
        try { active.close(); } catch (_) { /* best-effort */ }
        active = null;
      }
      if (parent) {
        if (!keep) {
          try { parent.deleteBranch(name); } catch (_) { /* best-effort */ }
        }
        if (ownsParent) {
          try { parent.close(); } catch (_) { /* best-effort */ }
        }
        parent = null;
      }
      activeName = null;
      throw err;
    }
  };

  const teardown = () => {
    const name = activeName;
    const conn = active;
    const heldParent = parent;
    const shouldCloseParent = ownsParent && heldParent !== null;
    active = null;
    activeName = null;
    parent = null;
    if (conn) {
      try { conn.close(); } catch (_) { /* best-effort */ }
    }
    if (name && !keep) {
      if (heldParent) {
        try { heldParent.deleteBranch(name); } catch (_) { /* best-effort */ }
      } else if (typeof fileOrConn === 'string' && !memory) {
        let cleaner = null;
        try {
          cleaner = pgarbor.connect(fileOrConn, { ...opts, create: false, branch: from });
          cleaner.deleteBranch(name);
        } catch (_) {
          /* best-effort */
        } finally {
          if (cleaner) {
            try { cleaner.close(); } catch (_) { /* best-effort */ }
          }
        }
      }
    }
    if (shouldCloseParent) {
      try { heldParent.close(); } catch (_) { /* best-effort */ }
    }
  };

  const current = () => {
    if (!active) throw new pgarbor.PgarborError('08003', 'branch harness is not set up; call setup() first');
    return active;
  };

  return {
    setup,
    teardown,
    branch: () => {
      if (!activeName) throw new pgarbor.PgarborError('08003', 'branch harness is not set up; call setup() first');
      return activeName;
    },
    connection: current,
    exec: (sql) => current().exec(sql),
    execParams: (sql, params) => current().execParams(sql, params),
    withBranch: (fn, branchOpts) => current().withEphemeralBranch(fn, branchOpts),
  };
}

module.exports = { withBranchTest, createBranchHarness };
