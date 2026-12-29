'use strict';
// Zero-dependency embedded driver-adapter helpers for Drizzle ORM and Prisma.
const { encodeParam } = require('./index');

// Minimal PostgreSQL OID -> Prisma ColumnTypeEnum numeric mapping.
const PRISMA_COLUMN_TYPE = Object.freeze({
  16: 3,    // bool -> Boolean
  17: 13,   // bytea -> Bytes
  20: 1,    // int8 -> Int64
  21: 0,    // int2 -> Int32
  23: 0,    // int4 -> Int32
  25: 7,    // text -> Text
  114: 11,  // json -> Json
  700: 2,   // float4 -> Float
  701: 3,   // float8 -> Double
  1043: 7,  // varchar -> Text
  1082: 9,  // date -> Date
  1083: 8,  // time -> Time
  1114: 10, // timestamp -> DateTime
  1184: 10, // timestamptz -> DateTime
  1700: 4,  // numeric -> Numeric
  2950: 15, // uuid -> Uuid
  3802: 11, // jsonb -> Json
});

const ALLOWED_ISOLATION_LEVELS = new Set([
  'READ UNCOMMITTED',
  'READ COMMITTED',
  'REPEATABLE READ',
  'SERIALIZABLE',
]);

function mapPgOidToPrismaType(oid) {
  return Object.hasOwn(PRISMA_COLUMN_TYPE, oid) ? PRISMA_COLUMN_TYPE[oid] : 7;
}

function runQuery(connection, sql, params) {
  if (params && params.length > 0) {
    return connection.execParams(sql, params.map(encodeParam));
  }
  return connection.exec(sql);
}

function toRowObjects(columns, rows) {
  return rows.map((row) => {
    const obj = {};
    for (let i = 0; i < columns.length; i += 1) {
      obj[columns[i]] = row[i];
    }
    return obj;
  });
}

/**
 * Create a lightweight zero-dependency adapter compatible with `drizzle-orm/pg-proxy`.
 *
 * `adapter.drizzleCallback(sql, params, method)` supports `all`, `get`, `values`, and `execute`.
 */
function createDrizzleAdapter(connection) {
  let txDepth = 0;

  const query = async (sql, params = []) => {
    const res = runQuery(connection, sql, params);
    return {
      columns: res.columns,
      rows: res.rows,
      rowCount: res.rowCount,
      tag: res.tag,
    };
  };

  const execute = async (sql, params = []) => {
    const res = runQuery(connection, sql, params);
    return res.rowCount >= 0 ? res.rowCount : 0;
  };

  const drizzleCallback = async (sql, params = [], method = 'all') => {
    const res = runQuery(connection, sql, params);
    if (method === 'execute') {
      return { rows: [], rowCount: res.rowCount };
    }
    if (method === 'values') {
      return { rows: res.rows };
    }
    if (method === 'get') {
      return { rows: res.rows.length ? res.rows[0] : [] };
    }
    if (method === 'all') {
      return { rows: res.rows };
    }
    throw new TypeError(`unsupported drizzle query method: ${method}`);
  };

  const batch = async (queries) => {
    const results = [];
    for (const item of queries) {
      results.push(await query(item.sql, item.params || []));
    }
    return results;
  };

  const transaction = async (fn) => {
    const sp = txDepth > 0 ? `pga_sp_${txDepth}` : null;
    txDepth += 1;
    connection.exec(sp ? `SAVEPOINT ${sp}` : 'BEGIN');
    try {
      const value = await fn(adapter);
      connection.exec(sp ? `RELEASE SAVEPOINT ${sp}` : 'COMMIT');
      return value;
    } catch (err) {
      try {
        if (sp) {
          connection.exec(`ROLLBACK TO SAVEPOINT ${sp}`);
          connection.exec(`RELEASE SAVEPOINT ${sp}`);
        } else {
          connection.exec('ROLLBACK');
        }
      } catch (_) {
        /* preserve original error */
      }
      throw err;
    } finally {
      txDepth -= 1;
    }
  };

  const adapter = {
    provider: 'pg',
    adapterName: 'pgarbor-embedded-drizzle',
    query,
    queryObjects: async (sql, params = []) => {
      const res = runQuery(connection, sql, params);
      return toRowObjects(res.columns, res.rows);
    },
    execute,
    batch,
    transaction,
    drizzleCallback,
    close: async () => connection.close(),
  };

  return adapter;
}

function buildPrismaQueryable(connection) {
  const queryRaw = async ({ sql, args = [] }) => {
    const res = runQuery(connection, sql, args);
    const last = res.all && res.all.length ? res.all[res.all.length - 1] : { columns: [], rows: [] };
    const columnNames = last.columns.map((c) => c.name);
    const columnTypes = last.columns.map((c) => mapPgOidToPrismaType(c.type_oid));
    return {
      columnNames,
      columnTypes,
      rows: last.rows,
    };
  };

  const executeRaw = async ({ sql, args = [] }) => {
    const res = runQuery(connection, sql, args);
    return res.rowCount >= 0 ? res.rowCount : 0;
  };

  return { queryRaw, executeRaw };
}

/**
 * Create a lightweight zero-dependency Prisma DriverAdapter-compatible object over a Connection.
 */
function createPrismaAdapter(connection) {
  const base = buildPrismaQueryable(connection);

  const executeScript = async (script) => {
    connection.exec(script);
  };

  const startTransaction = async (isolationLevel) => {
    if (isolationLevel !== undefined) {
      const normalized = String(isolationLevel).trim().toUpperCase();
      if (!ALLOWED_ISOLATION_LEVELS.has(normalized)) {
        throw new TypeError(`unsupported isolation level: ${isolationLevel}`);
      }
      connection.exec(`BEGIN ISOLATION LEVEL ${normalized}`);
    } else {
      connection.exec('BEGIN');
    }

    let finished = false;
    const tx = buildPrismaQueryable(connection);
    return {
      provider: 'postgres',
      adapterName: 'pgarbor-embedded-prisma',
      options: { usePhantomQuery: false },
      queryRaw: tx.queryRaw,
      executeRaw: tx.executeRaw,
      commit: async () => {
        if (finished) return;
        finished = true;
        connection.exec('COMMIT');
      },
      rollback: async () => {
        if (finished) return;
        finished = true;
        connection.exec('ROLLBACK');
      },
    };
  };

  return {
    provider: 'postgres',
    adapterName: 'pgarbor-embedded-prisma',
    queryRaw: base.queryRaw,
    executeRaw: base.executeRaw,
    executeScript,
    startTransaction,
    dispose: async () => connection.close(),
  };
}

module.exports = {
  createDrizzleAdapter,
  createPrismaAdapter,
  mapPgOidToPrismaType,
  PRISMA_COLUMN_TYPE,
};
