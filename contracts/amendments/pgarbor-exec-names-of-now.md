# Names of now under a transaction snapshot

- `TableDesc.renamed_labels`: enum labels renamed after the transaction's snapshot. Rows read at the snapshot show the
  label of now, as in PostgreSQL, which stores the label's OID.
- `ExecTxn::lock_named_relation`: `lock_relation` for LOCK TABLE, which looks the name up again after a wait. A stale
  snapshot is no error there.
