# triggers-02: referential-integrity trigger state per partition

- catalog: `ForeignKey` gains `partition_check_triggers` and `partition_action_triggers`, the
  `tgenabled` of the triggers PostgreSQL clones onto each partition of the referencing and the
  referenced table. A partition without an entry has them enabled.
