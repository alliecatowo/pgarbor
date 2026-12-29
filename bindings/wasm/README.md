# `@alliecatowo/pgarbor-wasm`

Zero-dependency JavaScript/TypeScript wrapper around `pgarbor-wasm` with multi-tab
OPFS + WebLocks (`navigator.locks`) + `BroadcastChannel` coordination.

## Quick start

```js
import init, * as wasm from './pkg/pgarbor_wasm.js';
import { open, createOpfsCoordinator } from '@alliecatowo/pgarbor-wasm';

await init();
const coordinator = createOpfsCoordinator({ fileName: 'app.pga', lockTimeoutMs: 5000 });
const existing = await coordinator.readBytes();

const db = await open({
  module: wasm,
  createModule: () => wasm, // pass a fresh-instance factory to support re-importBytes()
  bytes: existing ?? undefined,
  coordinator,
});

db.exec('CREATE TABLE items(id int primary key, label text)');
db.query('INSERT INTO items VALUES ($1, $2)', [1, 'hello']);
const res = db.query('SELECT id, label FROM items');
console.log(res.rows); // [['1', 'hello']]

await coordinator.writeBytes(db.exportBytes(), 'commit');
```

## Multi-tab OPFS coordination (`opfs-worker.js`)

- **WebLocks serialization**: `readBytes()` acquires a `shared` lock; `writeBytes()`,
  `transact()`, and `deleteFile()` acquire an `exclusive` lock on the same lock name.
- **Lock timeout failover**: If a lock is not acquired within `lockTimeoutMs`, a
  `LockTimeoutError` (`sqlstate: '55P03'`) is raised or routed to `onLockTimeout` so
  callers can fall back gracefully (e.g. volatile in-memory mode or retry).
- **Change broadcasts**: Successful writes and deletes emit `{ type: 'db-changed',
  fileName, tabId, version, timestamp, reason }` on `BroadcastChannel`. Receiving
  tabs mark `stale = true` and fire `onChange` listeners; self-originated messages
  are ignored.
- **Safari / private browsing fallback**: Writes use `createSyncAccessHandle()`
  inside a Dedicated Worker (since Safari does not support `createWritable()` in
  Window contexts). `SecurityError` and `NotAllowedError` transparently fall back
  to volatile in-memory storage. Every `SyncAccessHandle` is closed in `finally`.
- **SharedWorker / DedicatedWorker RPC**: Use `attachWorkerHandler(coordinator, target)`
  to serve `read`, `write`, `delete`, and `status` requests over any `MessagePort`
  or Worker global.

## Tests

```sh
node --test
```
