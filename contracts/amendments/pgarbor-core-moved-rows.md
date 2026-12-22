# pgarbor-core / pgarbor-exec: rows that went to another partition

- `Txn::move_row_away` notes that an UPDATE deletes a row to store it in another partition. The commit
  publishes it in `RowMarks` until every transaction that could still find the row in its old place is over.
- `Txn::row_moved_away` and `rowstore::check_not_moved`: a statement that locks such a row and finds it gone
  fails with 40001 `tuple to be locked was already moved to another partition due to concurrent update`,
  instead of taking it for deleted. ON CONFLICT starts over instead, as in PostgreSQL.
