# pgarbor-sql: `DetachMode`

`AlterTableCmd::DetachPartition` and `ExtraStatement::DetachPartition` carry
`mode: DetachMode { Plain, Concurrently, Finalize }`. A concurrent detach is bound with an
`OnTypedTable` ADD CHECK that repeats the partition constraint on the former partition.
