# pgarbor-exec: `IndexDesc::checks`

`IndexDesc` (CONTRACT) gains `checks: Vec<Option<KeyCheck>>`, parallel to `keys`: what the compress
function of each user operator class refuses to index (`pgarbor_catalog::index_am::key_check`).
Entry maintenance raises PostgreSQL's error for such a key. intarray's GiST classes need it: their
indexes are searched by rechecking every row, so nothing else calls their compress functions.
