# Served schema diff and list status

`branch diff` runs through the branch control protocol when a running server owns the file and continues to use a read-only open when invoked directly. The branch control reply carries optional diagnostic stderr. If the registry cannot be read, `branch list` still reports its branch metadata with unknown (omitted in JSON) served state and a warning.
