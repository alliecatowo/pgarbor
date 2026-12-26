// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { isDeepStrictEqual } from 'node:util';

const identifier = { type: 'string', pattern: '^[A-Za-z_][A-Za-z0-9_]{0,62}$' };
const names = (maxItems) => ({
  type: 'array',
  items: identifier,
  minItems: 1,
  maxItems,
  uniqueItems: true,
});
export const comparison = {
  table: identifier,
  keys: { ...names(4), description: 'Unique non-null key columns in both branches.' },
  columns: { ...names(16), description: 'Non-key columns to compare by text representation.' },
  examples: {
    type: 'integer',
    minimum: 0,
    maximum: 10,
    description:
      'Maximum rows to show per change kind. Defaults to 0. Only request authorized synthetic values.',
  },
};

const limit = 500;
const quote = (id) => '"' + id.replaceAll('"', '""') + '"';

function index(rows, width) {
  const map = new Map();
  for (const row of rows) {
    const key = row.slice(0, width);
    const id = JSON.stringify(key);
    if (key.includes(null) || map.has(id))
      throw Error('Each key must be non-null and unique on both branches. Try a composite key.');
    map.set(id, { key, values: row.slice(width) });
  }
  return map;
}

export function compareRows({ base, branch, table, keys, columns, examples = 0 }, run) {
  const fields = [...keys, ...columns];
  if (base === branch || new Set(fields).size !== fields.length)
    throw Error('Choose distinct branches and non-overlapping key and value columns.');
  const source = '"public".' + quote(table);
  // Ask for metadata separately so a cast never hides a change in type.
  const sql =
    'SELECT ' +
    fields.map(quote).join(',') +
    ' FROM ' +
    source +
    ' LIMIT 0;\n' +
    'SELECT ' +
    fields.map((k) => quote(k) + '::text AS ' + quote(k)).join(',') +
    ' FROM ' +
    source +
    ' LIMIT ' +
    (limit + 1);
  function heads() {
    const { branches } = JSON.parse(run(['branch', 'list']));
    return [base, branch].map((name) => {
      const head = branches.find((b) => b.name === name && b.state === 'active');
      if (!head?.id || !Number.isSafeInteger(head.head_seq))
        throw Error('Cannot verify an active branch head.');
      return { name, id: head.id, sequence: head.head_seq };
    });
  }
  function project(name) {
    const report = JSON.parse(
      run(['exec', '--read-only', '--branch', name, '--command-stdin'], sql),
    );
    const [meta, data] = report.statements;
    if (
      !report.ok ||
      report.branch !== name ||
      report.statements.length !== 2 ||
      meta.columns?.length !== fields.length ||
      data.columns?.length !== fields.length ||
      !fields.every(
        (field, i) =>
          meta.columns[i].name === field &&
          Number.isInteger(meta.columns[i].type_oid) &&
          data.columns[i].name === field &&
          data.columns[i].type_oid === 25,
      ) ||
      !Array.isArray(data.rows) ||
      data.tag !== 'SELECT ' + data.rows.length ||
      !data.rows.every(
        (row) =>
          Array.isArray(row) &&
          row.length === fields.length &&
          row.every((v) => v === null || typeof v === 'string'),
      )
    )
      throw Error('Unexpected CLI projection. Check your CLI version and selected columns.');
    if (data.rows.length > limit)
      throw Error('Comparison exceeds 500 rows. Use query for a narrower sample.');
    return { types: meta.columns.map((c) => c.type_oid), rows: index(data.rows, keys.length) };
  }

  const initial = heads();
  const left = project(base),
    right = project(branch);
  if (!isDeepStrictEqual(initial, heads()))
    throw Error('Branch heads changed during comparison. Close writers and retry.');
  if (!isDeepStrictEqual(left.types, right.types))
    throw Error('Selected column types differ. Review schema changes first.');

  const counts = { added: 0, removed: 0, changed: 0, unchanged: 0 };
  const samples = { added: [], removed: [], changed: [] };
  const record = (kind, item) => {
    counts[kind]++;
    if (samples[kind].length < examples) samples[kind].push(item);
  };
  for (const id of [...new Set([...left.rows.keys(), ...right.rows.keys()])].sort()) {
    const a = left.rows.get(id),
      b = right.rows.get(id);
    if (!a) record('added', { key: b.key, after: b.values });
    else if (!b) record('removed', { key: a.key, before: a.values });
    else if (!isDeepStrictEqual(a.values, b.values))
      record('changed', { key: a.key, before: a.values, after: b.values });
    else counts.unchanged++;
  }
  const output = JSON.stringify({
    base: initial[0],
    branch: initial[1],
    schema: 'public',
    table,
    keys,
    columns,
    beforeRows: left.rows.size,
    afterRows: right.rows.size,
    counts,
    ...(examples ? { samples, examplesPerKind: examples } : {}),
  });
  if (Buffer.byteLength(output) > 262144)
    throw Error('Comparison output exceeds 256 KiB. Request fewer examples.');
  return output;
}
