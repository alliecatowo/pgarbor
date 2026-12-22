# Nested INSERT assignments

`FieldAssignExpr` and `SubscriptAssignExpr` gain a `nested` flag. When set, the value expression is another assignment whose container has the selected field or subscript type (represented by a typed NULL placeholder). The executor passes the actual old field or element to the nested assignment after evaluating the parent container and subscript positions exactly once.
