# pgarbor-wire: the fast-path FunctionCall message

`contracts/crates/pgarbor-wire.md` says `FunctionCall` is answered `0A000`. It is now served, as
libpq's large-object calls need it: `function_call` decodes the message, `Session::function_call`
runs the function, and the reply is `Backend::FunctionCallResponse` (`V`) or ErrorResponse, then
ReadyForQuery.
