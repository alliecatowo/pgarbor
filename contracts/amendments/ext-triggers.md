# Trigger functions of extensions (CAT-EXT-05)

`lo`, `tcn`, `moddatetime`, `autoinc`, `insert_username` and `refint` are bundled. Their functions are
`pgarbor_exec::contrib_triggers`: the native registry's trigger signature has no trigger arguments, table
or assigned columns. A queued AFTER trigger event now carries the columns the UPDATE assigned
(`AfterEvent::Trigger::updated`), which `lo_manage` reads.
