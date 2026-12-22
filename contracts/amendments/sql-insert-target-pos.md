# sql: InsertTargetCol carries the column-list position

`binder::values::InsertTargetCol` gains `pos: Option<u32>`, the source position of the column name in
an explicit INSERT (or MERGE INSERT) column list. It is used only to position the 42601
`INSERT has more target columns than expressions` error at the first target column without a value,
as PostgreSQL does. Implicit column lists carry `None`.
