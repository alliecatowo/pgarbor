# pgarbor-catalog: privileges on system columns

`Relation` gains `system_acls` (serde default empty): the `attacl` of its system columns, by attribute number.
`Relation::column_acl`, `set_column_acl`, `column_acls` and `system_column` read and write the ACL of any column;
code that looks at privileges uses them instead of `Column::acl`. `SYSTEM_COLUMNS` lists the system columns.
