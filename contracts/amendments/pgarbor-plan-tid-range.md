# A Tid Range Scan reads its range

`TidTest::End` now carries the end of the range: `upper`, `inclusive` and `value`. The executor evaluates the values once
for each scan, as it does for the other tests, and no longer tests the conditions on every row of the table.

`ExecTxn::rows_moved` (core `Txn::rows_moved`) tells whether a row of a table can have another slot (`ctid`) than its row
id. If none can, the scan starts at the lower end and stops at the upper one. Otherwise it reads the versions of all rows
once, takes the slots in the range, and returns the rows in the order of their slots.
