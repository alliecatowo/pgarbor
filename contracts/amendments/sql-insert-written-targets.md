# sql: BoundInsert keeps indirected column targets as written

`BoundInsert` gains `written: Option<Box<WrittenInsert>>`, set only when a column-list entry has a
subscript or field selector. It holds each entry's attnum and selector path in written order and, for
a `VALUES` source, the values before they are folded into one value per column. Only the deparser
reads it, so stored routine bodies and rules print the targets PostgreSQL prints.
