# pgarbor-exec: AFTER ROW triggers pin the pages of their rows

PostgreSQL's `AfterTriggerExecute` fetches the old and new tuple by `ctid` and keeps their pages
pinned while the trigger runs, so `heap_page_prune_opt` leaves those pages alone and the row versions
the trigger writes go elsewhere.

## Change

`AfterEvent::Trigger` gains `slots: [Option<u64>; 2]` (old, new). `ExecTxn` gains `pin_pages` and
`unpin_pages` (defaulted), implemented by core `Txn`; `Txn::alloc_slot_near` does not prune a pinned page.
