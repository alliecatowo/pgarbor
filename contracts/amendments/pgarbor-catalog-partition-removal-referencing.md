# Partition removal checks name the referencing table

`FollowUp::CheckPartitionRemoval` gains `referencing`, the name of the table the foreign key was
declared on. A departing partition's copy of a key is checked on the partition itself, but
PostgreSQL 18.6 reports the declaring table in `DETAIL` and `TABLE NAME`.

The follow-up also carries `departed`, the detached partition. Only rows whose referenced row left
with it fail, so a row that already had no referenced row (a NOT VALID key) passes.
