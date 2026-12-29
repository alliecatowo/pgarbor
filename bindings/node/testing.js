'use strict';
// Framework-agnostic test helpers for node:test, Vitest, and Jest.
const pgarbor = require('./index');

function isConnection(target) {
  return Boolean(target && typeof target === 'object' && typeof target.withEphemeralBranch === 'function');
}

/**
 * Run `fn(branchConn)` on an isolated scratch branch, always cleaning up on return, throw, or rejection.
 * Accepts either an open Connection or a database file path.
 */
function withBranchTest(dbOrPath, fn, opts = {}) {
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
  const { from = 'main', prefix = 'ephemeral', keep = false } = opts;
  let parent = null;
  let ownsParent = false;
  let active = null;
  let activeName = null;
  let seq = 0;

  const setup = () => {
    if (isConnection(fileOrConn)) {
      parent = fileOrConn;
      ownsParent = false;
    } else {
      parent = pgarbor.connect(fileOrConn, opts);
      ownsParent = true;
    }
    seq += 1;
    const name = `${prefix}-${process.pid}-${Date.now()}-${seq}`;
    try {
      parent.createBranch(name, from);
      if (ownsParent) {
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
    const shared = !ownsParent ? parent : null;
    active = null;
    activeName = null;
    parent = null;
    if (conn) {
      try { conn.close(); } catch (_) { /* best-effort */ }
    }
    if (name && !keep) {
      if (shared) {
        try { shared.deleteBranch(name); } catch (_) { /* best-effort */ }
      } else if (typeof fileOrConn === 'string') {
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
