# plan: `TableRef::select_acl`

Scans check `SELECT` on the columns the statement references (`select_cols`), not on those they decode.
`select_acl` names the relation whose ACL decides (an inheritance child names its parent); `None`
means the statement does not read the relation, as for an `UPDATE` without column references.
