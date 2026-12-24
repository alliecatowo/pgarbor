# Foreign keys depend on the partitions of a referenced partitioned table

`pgarbor_catalog::depend::DepGraph::build` gains one edge kind: a foreign key whose referenced table `P`
is partitioned depends (Normal) on every partition below `P`, at any depth. A `DROP` of such a partition
is then refused under RESTRICT, and CASCADE drops the foreign key, as in PostgreSQL 18.7:

    ERROR  2BP01 cannot drop table pk2 because other objects depend on it
    DETAIL constraint rf_pid_fkey on table rf depends on table pk2

PostgreSQL keeps one `pg_constraint` row per referenced partition. PGArbor keeps one row per foreign key,
so the edge is derived from the current partition tree instead. It is a stand-in: when a row per referenced
partition exists, the edge is that row's and `derive_referenced_partitions` goes away.

- Only the constraint the user wrote counts: copies on partitions of a referencing table (`parent != 0`)
  add no edges.
- The edges follow ATTACH and DETACH: a detached partition has no edge and drops freely.
- The rule is not limited by the targets of one `DROP`. PostgreSQL reports the first dependent found, and
  that depends on the order of the targets (`DROP TABLE pk2, pk` names `pk2`; `DROP TABLE pk, pk2` names
  `pk`), so an edge to a partition is kept even when its ancestor is dropped by the same command.
- No other operation reads these edges as a restriction: TRUNCATE, DETACH and DML checks are unchanged.
- `pg_depend` shows the new rows, as PostgreSQL does.
- Known difference in line order: PostgreSQL creates a referenced partition's row when the partition joins,
  so a key made directly on a table before it was attached is listed ahead of the key on the root. PGArbor
  lists them by the order in which the keys were made. The errors and the dropped objects are the same.
