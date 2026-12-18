# Whole-row reads of relations with virtual generated columns

SQL-05 normally represents a whole-row reference as a column with attribute
number zero. The planner then reconstructs the composite from physical slots.
That would expose storage NULLs for virtual generated columns.

For a relation with virtual columns expanded in its namespace, the binder
instead builds the composite using that alias's bound expressions. The result
retains the relation row type, dropped field positions and the whole-row access
requirement. A tableoid null test distinguishes an unmatched outer join from
a real row containing only NULLs, before evaluating the generation expressions.
Other whole-row references keep attribute number zero. No storage format or
public interface changes.
