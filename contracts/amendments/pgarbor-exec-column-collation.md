# pgarbor-exec: `ColDesc::collation`

`ColDesc` gains `collation` (`attcollation`). Foreign-key checks compare the key values they read under the
collation of the column, so that a nondeterministic collation matches the strings it calls equal.
