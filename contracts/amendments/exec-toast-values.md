# exec / storage format: values stored out of line

* PGArbor keeps every value with its row. Which values PostgreSQL would have moved to the TOAST table, compressed
  or not, follows from the row and from the settings of its columns when it was written
  (`pgarbor_types::physical::stored_values`, `pgarbor_types::varlena`).
* A row longer than the TOAST threshold has a header with marker `0xB8 | flags` instead of `0xA8 | flags`. After the
  fields of the header (amendment `pgarbor-common-row-versions`) it has the number of long values and for each its
  `attnum` and `chunk_id << 4 | compressed << 3 | storage << 1 | lz4` (LEB128; storage 0 `x`, 1 `e`, 2 `m`): `LongValue`.
  * `compressed` marks a value the row was handed compressed (an unchanged one, or CLUSTER and VACUUM FULL); it
    is compressed before any other step of toasting.
  * `chunk_id`s come from the row numbers of the TOAST table. An UPDATE that leaves a value alone keeps its
    entry. CLUSTER and VACUUM FULL keep `chunk_id` and method and take the present storage of the column; a
    rewrite by ALTER TABLE makes new entries.
  * Within one row they ascend from the widest value down. PostgreSQL's follow the order of moving out, which can
    differ; `ctid` has that order.
  * Older versions cannot read files with such rows: the first commit after one is written sets the required
    feature bit 32 of the superblock (`FEATURE_LONG_VALUES`), so they refuse the file with `unsupported features
    0x0000000100000000`. Compaction and export keep the bit. A file without long values has no bit and stays
    readable by them. Rows without the marker, of older files, stay readable: they
    have PGLZ, the present storage of the column and a `chunk_id` made from row and column, counted down from 2^32 - 1.
* A TOAST table is a `VirtualScan` over its owner's rows (`pgarbor_exec::toast`), never an index scan. `ctid` is the
  place the chunk has when the live rows are stored one after the other. `xmin`, `cmin` and `cmax` return 0A000, as
  does a value of a type whose bytes on disk `varlena::content` does not know.
* `pg_column_size`, `pg_column_compression` and `pg_column_toast_chunk_id` of a table column get the facts from the
  scan, in a slot with the pseudo attribute `STORED_FORMS_ATTNUM`. The planner adds the slot and its two arguments;
  EXPLAIN hides them. Where it cannot (a column read through a sub-query, in DML, or of partitions whose columns are
  numbered differently) the last two return 0A000, and the size is that of the value without its row.
* A branch merge copies rows with their entries: two rows that got the same `chunk_id` in different branches
  share it afterwards.
* The dead-row record of amendment `exec-heap-space` has one more number, the bytes its TOAST chunks take. A record
  without it counts full chunks.
