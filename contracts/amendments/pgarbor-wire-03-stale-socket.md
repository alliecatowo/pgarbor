# WIR-18 Unix socket recovery during bind

This change narrows the stale socket rule in the listener module. A failed
connection alone does not identify a stale socket. Preserve regular files,
directories and symbolic links, including links to sockets. Return SQLSTATE
`58030` when the entry is unsuitable or a probe is inconclusive. A live
listener retains the existing address-in-use diagnostic.

Only remove a socket after connection refusal and a second non-following
metadata check matching its original device and inode. The check and unlink
are separate system calls. Callers must use a private directory without
concurrent path writers. This change covers the pre-bind probe. It does
not change server shutdown or rollback behavior.
