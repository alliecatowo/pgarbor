# `tablefunc` (CAT-EXT-05)

Its functions run queries, so they are in `pgarbor_exec::tablefunc`, not in `pgarbor_types::contrib` and
not in the native registry, whose values are single results. `pgarbor_catalog::native::bundled` names the
module users may declare `LANGUAGE c` functions of (`$libdir/tablefunc`); their `probin` calls go to the
same code. `Control::composites` are row types made before the functions of an extension.
