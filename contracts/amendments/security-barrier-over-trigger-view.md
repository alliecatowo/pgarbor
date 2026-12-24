# Security barrier view over a view with triggers or rules

PostgreSQL 18.7 loses the WHERE condition of a `security_barrier` view for UPDATE, DELETE and MERGE when the view
below it carries out the change with INSTEAD OF triggers or `DO INSTEAD` rules: the statement reaches rows the
view does not show. PGArbor does the same, because an application has to behave the same on both. The conditions
of views without `security_barrier` are applied, and so are those of any view over a table.
