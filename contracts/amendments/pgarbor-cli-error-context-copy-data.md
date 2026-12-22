# pgarbor-cli: CONTEXT and COPY data in JSON reports

- `ErrorJson` and `ScriptErrorJson` gain `context`, the PostgreSQL CONTEXT text. Omitted when there is none.
- `ExecStatementJson` gains `copy_data`, what `COPY ... TO STDOUT` sent (binary data is converted lossily).
  Omitted when there is none.
