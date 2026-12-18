# WIR-18 and WIR-19 listener lifetime

After binding, Server records the device and inode of each socket before
starting the accept threads. At shutdown and on thread startup failure,
only an entry that is still a socket with the recorded identity is removed.
A missing or unreadable entry is left alone. Direct callers of accept_loop
must retain ownership of the path until the loop starts.

Use a private directory. Identity checking and unlinking are separate
operations and cannot protect against concurrent directory modifications.
