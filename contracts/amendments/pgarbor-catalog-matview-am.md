# Table access methods on views and ALTER TABLE

`ViewSpec` gains `access_method` (materialized views, `USING name`) and `AlterTableCmd` gains
`SetAccessMethod` (`SET ACCESS METHOD`, catalog `set_access_method`). Only `pg_class.relam` changes.
