# PGArbor Cloud internal rehearsal

Source-available under [PolyForm Small Business](LICENSE). No public listener, live checkout, customer credentials or shared tenant storage. Use a trusted operator, an empty directory and disposable fixtures. Build the CLI from a checkout with `exec --command-stdin`.

```sh
mise exec -- cargo build --locked -p pgarbor-cli
export PGARBOR_BIN="$PWD/target/debug/pgarbor"
python3 -m unittest discover -s cloud -v
python3 cloud/billing.py
# Optional read-only check using an authenticated Stripe CLI in the sandbox
python3 cloud/billing.py --check-sandbox
```

The integration test creates a workspace, forks a real file, isolates an update, verifies an offline export, denies a request under a different project ID, enforces project limits and expires the preview. SQLite records timings and file sizes for successful operations. Expiry denies subsequent use and soft-deletes the branch. Physical bytes and backups are not purged.

The catalog uses PGArbor-only sandbox lookup keys. The pricing check rejects live prices and mismatched amounts, currencies or recurrence. It cannot create subscriptions or accept payments.

This is a local operator library. Its caller is trusted. There is no user authentication, hostile SQL isolation, cross-machine fencing, background reaper, durable job recovery, invoice ledger, regulated-data support or export retention service. The SQLite transaction cannot roll back a CLI side effect. Reconcile files after an interrupted operation before retrying. Only project and preview counts are enforced. See [commercial launch gates](../docs/COMMERCIAL.md).
