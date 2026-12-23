# Amendment: ConstraintSpec carries the constraint's cursor position

Crate: pgarbor-catalog (`ddl::spec::ConstraintSpec`), filled by pgarbor-sql (`binder::ddl_constraint`).

- New field `position: Option<u32>`: the 1-based cursor position of the constraint as written (its `CONSTRAINT`
  keyword when named, else its `PRIMARY` or `UNIQUE` keyword). `ConstraintSpec::new` sets `None`.
- Used only where PG reports an error at `constraint->location`: the `USING INDEX` checks of
  `transformIndexConstraint` (index does not exist, is already associated, does not belong to the table, is not
  valid, is not a unique index, contains expressions, is a partial index, is a deferrable index, is not a btree).
- Other constraint errors keep no position, as before.

Second field, same struct: `check_system_vars: bool`. A CHECK whose expression also reads a system column or
the whole row sets it. `con_add_check` then names an unnamed CHECK after the table alone (PG counts that Var
when it picks the name, `AddRelationNewConstraints`). `ConstraintSpec::new` sets it to `false`.
