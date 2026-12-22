# pgarbor-catalog: `SequenceStateRow::stored_value`

`SequenceStateRow` gains `stored_value: i64`, the state row's value regardless of `is_called`.
`last_value` stays `None` for an uncalled sequence (`pg_sequences`), which loses the value set by
`setval(s, n, false)` or `RESTART WITH n`; `pg_get_sequence_data` must report it, and `dump`
reads it to restore sequence positions.
