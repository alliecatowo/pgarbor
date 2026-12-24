# pgarbor-catalog: `StoredExpr::generated_aliases`

A stored view is SQL text. Where the printer makes up a range table alias (`t_1` for a second `t`), the
text has to write it to read back, and the next binding cannot tell it from one the user wrote. PG stores
a query tree with no such alias and makes it up on every read, from the names the relations have then.

`StoredExpr` gets `generated_aliases: Vec<String>`: the relation aliases in `sql` that the printer made up.
A binding of stored text treats them as not written, so the printer chooses again. An alias the query also
writes itself somewhere is not recorded. Serialized only when not empty; text written before has none and
keeps its aliases, as it did.
