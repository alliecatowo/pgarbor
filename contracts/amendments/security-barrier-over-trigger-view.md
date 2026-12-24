# Security barrier view over a view with INSTEAD OF triggers

PostgreSQL 18.7 drops the WHERE condition of a `security_barrier` view for UPDATE, DELETE and MERGE when the view
below it carries out the change with INSTEAD OF triggers: the statement reaches rows the view does not show.
PGArbor applies the condition, before the statement's own conditions. Without `security_barrier` both do the same.
