# pgarbor-catalog / pgarbor-exec: indexes on user operator classes and access methods

- `Index` and `IndexSpec` gain `user_am`: the `pg_am` OID of the access method made by CREATE ACCESS
  METHOD that USING named, 0 for a builtin one (default when absent from stored rows). `method` stays the
  behavior: for a user access method, the builtin method its handler function implements
  (`index_am::method_of`). `Index::am_oid()` is `pg_class.relam`.
- `index_am::KeyRule` gains `Compared` and `HashBy`; `key_rule` and `search_strategy` take the catalog
  environment because the class can be a user class.
- `IndexDesc` gains `support`: support function 1 of each key whose rule calls it.
- On-disk: a btree index with a `Compared` key stores `[index oid][rowid]` -> `[rowid][encoded row of the
  key values]` (`index_method::compared`). Entries are ordered by the comparison function when they are
  read; writers of a unique one are serialized by a lock on the index prefix. Every other btree index
  keeps the layout of ARCHITECTURE section 4.
- A type whose default btree class is a user class with its own order sorts with that class's operators:
  the binder stores them in `SortKey::using_op`.
