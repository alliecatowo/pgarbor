# pgarbor: `StatementOutput.binary`

`StatementOutput` (CONTRACT) gains `binary: bool`. It is true for FETCH from a `BINARY` cursor run by a
simple Query; the wire crate then sends the RowDescription and DataRows in binary format. The extended
protocol is unchanged: the Bind result formats decide there.
