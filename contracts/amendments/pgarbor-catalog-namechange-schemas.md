# NameChange::Type and NameChange::Function carry schema names

`ddl::spec::NameChange::{Type, Function}` now hold `old_schema`, `old`, `new_schema`, `new`.
Stored text must tell same-named objects of different schemas apart, and SET SCHEMA has to
rewrite the qualifier; a single `old`/`new` pair could do neither.

`NameChange::RegObject` covers `'name'::regconfig` and `::regdictionary` constants, and
`CatalogTxn::alter_ts_following` runs a text search ALTER and re-prints the expressions that name
the object.
