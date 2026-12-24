# core, branches, catalog: the transaction id horizon of a file

- A new file starts at `NextXID` 752 and `oldestXID` 744, as a fresh PostgreSQL 18.6 cluster does.
  The oldest id is stored in the directory tree (`Moldest_xid`), and export and detach keep it.
  A file without the key was made by an older build: its oldest id stays 3 and its ids are unchanged.
- `Database` gains `frozen_xid` and `catalog_frozen_xid`, and `RelationStats` gains `frozen_xid` and
  `freeze_limit`, all defaulting to 0.
- `standalone_directory_entries` takes the oldest id.
- `SessionInfo` and `ExecTxn` gain `oldest_xid`.
- `BoundVacuum` gains `freeze` and `skip_database_stats`.
