# Streaming query output and transaction completion

This amends `pgarbor-wire-01-copy-channel-and-streaming.md`. `Session::simple_query_streaming`
invokes its fallible consumer before committing the statement, so consumer errors can roll back
implicit writes. The callback observes provisional output; commit errors are reported by the final
`SimpleQueryOutput`. For delivery that must follow commit, `simple_query_streaming_checked` separates
a fallible result check from post-commit emission. The wire handler encodes data rows in the check
and queues CopyDone, result messages and CommandComplete only after statement completion. Transport
errors during later delivery stop the query string; they cannot reverse a durable commit.
