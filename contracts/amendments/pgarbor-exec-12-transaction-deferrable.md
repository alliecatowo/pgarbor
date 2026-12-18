# Live transaction deferrability in current_setting

The executor needs the same transaction flag used by SHOW. BEGIN and SET TRANSACTION
can override the default without modifying the session setting.

Add an object-safe ExecTxn::transaction_deferrable getter. TxnKv returns Some of
the live core flag. The default implementation returns None so existing adapters
continue to use GucAccess. No storage format, dependency edge, transaction behavior
or query interface changes. Both forms of current_setting share this lookup.

The session contract test compares SHOW with one- and two-argument lookups across
transaction boundaries. The recorded PostgreSQL cases are cmd-begin.modes-no-commas
and cmd-begin.deferrable-modifier.
