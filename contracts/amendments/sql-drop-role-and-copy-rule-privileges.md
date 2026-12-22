# Amendment: preserve role specifiers and COPY rule privileges through execution

DROP ROLE carries a Boolean special-role marker in `DropTarget`, so execution
checks the statement's CREATEROLE permission before resolving each name or
rejecting a special specifier. Other DROP targets set the marker to false.

`BoundCopy` carries the original `RulePrivilege` requirements of a rewritten
COPY query alongside the single executable query. The executor checks these
requirements before opening or writing a COPY endpoint.
