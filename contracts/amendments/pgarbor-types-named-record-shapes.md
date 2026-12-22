# pgarbor-types: named anonymous record shapes

`RecordShapes::named_record_type` registers a record shape that also carries column names and column
typmods, used for subquery whole rows and JSON record functions with a column definition list.
`named_fields` reads it back. Shapes made by `record_type` (`ROW(..)`) are unchanged.
