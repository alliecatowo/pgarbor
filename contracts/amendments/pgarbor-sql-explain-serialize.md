# EXPLAIN SERIALIZE

`ExplainOptions` gains `serialize: Option<ExplainSerialize>` (`pgarbor-sql`), and `ActualStats` gains
`serialization: Option<Serialization>` (`pgarbor-plan`), so EXPLAIN ANALYZE can report the size and
time of encoding the result rows.
