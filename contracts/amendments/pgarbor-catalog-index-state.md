# catalog: an index that is not valid has a state

* `model::Index::state: IndexState {Unready, Ready, Dead}` says what writers do with an index that is not
  `valid`: nothing, keep it up to date, or nothing any more. `is_ready()` and `is_live()` are
  `pg_index.indisready` and `indislive`. It is stored only when it is not `Unready`, so existing files and
  their invalid indexes read as before.
* `CatalogTxn::set_index_state(index, state)` changes it; `set_index_valid` resets it.
* `TableDesc::indexes` (exec) still has the valid indexes only. The ready ones that are not valid are in
  `TableDesc::unfinished`.
