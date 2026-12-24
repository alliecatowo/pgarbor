# SequenceOptions.logged

`GENERATED ... AS IDENTITY (... LOGGED | UNLOGGED)` chooses the identity sequence's persistence
(pg_dump writes it). `SequenceOptions` gains `logged: Option<bool>`; `None` follows the table.
