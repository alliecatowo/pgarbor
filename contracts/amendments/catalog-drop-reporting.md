# Objects reported to `sql_drop`

- `ObjClass::Policy` (class `pg_policy`) is added so that DROP POLICY can report the policy it removes.
- `BoundCreateTableAs::select_into` records that the statement was `SELECT ... INTO`, which event
  triggers see under the tag `SELECT INTO`.
