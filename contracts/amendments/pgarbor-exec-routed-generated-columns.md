# Amendment: stored generation expressions on a routed relation

`TableDesc` carries the stored generation expressions from the relation it describes,
bound to that relation's column slots and with its OID substituted for `tableoid`.
When an insert routes to a partition, the leaf's expressions are evaluated on the
routed row after its BEFORE ROW trigger. A trigger that returns NULL skips that
row before generation and insertion. COPY counts only rows actually inserted.

The existing planned generation expressions continue to serve ordinary inserts.
