# ColumnSpec carries the foreign options of an added column

`pgarbor_catalog::ddl::spec::ColumnSpec` gains `fdw_options`, filled by `ALTER TABLE ... ADD COLUMN ... OPTIONS (...)`
and empty elsewhere (CREATE FOREIGN TABLE keeps `ForeignTableSpec::columns`). `add_column` refuses them on a relation
that is not a foreign table.
