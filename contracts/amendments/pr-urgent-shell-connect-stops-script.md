# Amendment: a failed `\c` ends a script, as psql does

Status: proposed with the urgent-fix stack.

## Change

- In a script (a pipe, `-f`, `\i`, `-c`, or a saved query run from one), a `\c` that cannot connect ends the
  script at that point: no later statement runs on the old connection. The exit status is 2, or 3 with
  `ON_ERROR_STOP`, as psql 18.6 gives for the same input.
- An interactive session keeps its connection and prints the error, as psql does ("Previous connection kept").
- `ShellSettings` gains `connect_failed`, set by the failed `\c` and read by the script loops. The
  script loop's internal `Flow` gains `Abort`. Neither is shown to users.
