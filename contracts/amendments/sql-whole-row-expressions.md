# sql / plan / exec / catalog: whole-row references in stored expressions

* `QueryScope::row_type` is new: the row type a bare reference to the table has while a CHECK constraint, an
  index expression or a partition key is bound. `None` keeps the refusal (ALTER COLUMN TYPE .. USING).
* `deparse::TableColumns::table` is new: the name that a whole-row reference prints with (`t.*`).
* Stored expressions keep the whole-row reference. Readers spell it out as a row of the table's current
  columns (`binder::stored::spell_out_row`) before they evaluate it, so columns added later take part.
* Refused as in PostgreSQL: in a generated column (42P17), and in a CHECK that INHERITS or LIKE would copy
  (0A000).
