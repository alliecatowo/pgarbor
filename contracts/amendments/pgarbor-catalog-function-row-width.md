# pgarbor-catalog: `RelShape::function_natts`

`StoredExpr::shapes` records the columns a relation had when a text was written. A reprint after ADD COLUMN
raises a table's `natts`, because the text's alias lists for the table then name the new column. The alias
list of a function returning the table's row type does not, so the width it was written with is kept apart,
in the optional `function_natts`. Old files read without the field.
