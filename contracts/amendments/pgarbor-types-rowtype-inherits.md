# TypeEnv::rowtype_inherits

New default method (false): whether one table row type inherits from another. `plan_cast` uses it
to allow a child row to parent row conversion, which `RecordCoerce` applies by column name.
