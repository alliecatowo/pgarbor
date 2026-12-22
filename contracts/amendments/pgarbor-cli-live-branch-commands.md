# pgarbor-cli: branch commands on a served database

While `pgarbor serve` holds the database file, these commands run inside the serving process:
`branch create | list | rename | set-default | delete | restore | purge | apply` and
`branch snapshot create | list | drop`. Output, errors (message, detail, hint, SQLSTATE) and exit
status are the same as when the command opens the file itself. Confirmation is asked by the caller.

Control socket: request `{"op":"branch","request":{"op":<command>,"json":bool,"path":string}}`,
reply `{"ok":bool,"exit":n,"stdout":string,"error":null|{message,detail,hint,sqlstate}}`.
A server without this operation answers `bad request`.

The clients of a listener were given its branch name, so `rename` and `delete` (with or without `--force`) of a branch
that has a listener in the serving process (the primary branch, or one in use by `branch exec`) are
refused with exit 7.

Not yet forwarded (still exit 4): reset, compare, export, detach, link, resolve, compact.
