# Permission check for removing a stored setting

- `GucAccess` gains `check_reset(name)`: may the current role remove a stored setting of `name`.
- `Ddl::reset_database_config_all` takes that predicate; a superuser still removes every setting.
