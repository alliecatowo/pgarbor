# pgarbor-plan: InsertSpec.supplied_checks

Adds `supplied_checks` to `InsertSpec`: domain checks of supplied columns that the executor runs in
attnum order with `defaults`, so a failing check happens after earlier `nextval` defaults, as in
PostgreSQL.
