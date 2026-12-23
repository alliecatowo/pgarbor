# pgarbor-catalog: who a violated partition constraint names

`FollowUp::ValidatePartitionRows` gains `attaching`. ATTACH PARTITION reports the partition that stores the
row, CREATE TABLE ... PARTITION OF the default partition itself, as PostgreSQL does. ATTACH PARTITION checks
the rows of the new partition before those of the default partition.
