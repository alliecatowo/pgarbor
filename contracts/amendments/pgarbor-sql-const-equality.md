# pgarbor-sql: equality of constants in `BoundExpr`

`PartialEq` for `BoundExpr` treats a constant that holds a NaN (a float, a point, an array of them) as
equal to the same constant, as PostgreSQL's `equal()` does by comparing images. Without this a plan node
cannot find its own window or aggregate call in its output list.
