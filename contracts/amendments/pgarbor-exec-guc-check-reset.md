# `GucAccess::check_reset`

`GucAccess` gains a required `check_reset(name)`: the validation PostgreSQL runs before removing a
stored `ALTER ROLE|DATABASE ... RESET` entry (unknown name 42704, a parameter the current user may not
set 42501 or 55P02). `check_setting` now applies the same context rules as `SET`, so parameters fixed
at connection start cannot be stored. Only a superuser may store or remove a custom parameter
(`a.b`).

`RESET ALL` takes `check_reset` as a predicate (`reset_database_config_all`, `alter_role_setting`): a
superuser removes every stored setting, anyone else only those the predicate allows.
