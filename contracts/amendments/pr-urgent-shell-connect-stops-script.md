# Amendment: a failed `\c` ends a script, as psql does

Status: proposed with the urgent-fix stack.

## Change

- In a script (a pipe, `-f`, `\i`, or a saved query run from one), a `\c` that cannot connect ends the
  script at that point: no later statement runs on the old connection. The exit status is 2, or 3 with
  `ON_ERROR_STOP`, as psql 18.6 gives for the same input.
- With `-c`, the exit status is 1, with or without `ON_ERROR_STOP`, as in psql 18.6.
- A `\c` typed at a prompt that cannot connect keeps the session's connection ("Previous connection kept").
- In an interactive session, a failed `\c` in a file (`\i`, the startup file) or a saved query ends
  that file, rolls its transaction back and leaves the session with no connection, as psql 18.6 does:
  statements and commands that need one are refused, and `\c` has no connection to re-use.
- `ShellSettings` gains `connect_failed`, set by the failed `\c` and read by the script loops, and `disconnected`. The
  script loop's internal `Flow` gains `Abort`. Neither is shown to users.
