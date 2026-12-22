# Session server address

`SessionOptions`, `SessionRequest`, the core session, its diagnostics row and `ActivityRow` gain
`server_addr: Option<String>` and `server_port: Option<i32>`: the local side of a TCP connection,
None for Unix sockets and embedded sessions. `inet_server_addr()` / `inet_server_port()` read them;
the wire server fills them from the accepted stream.
