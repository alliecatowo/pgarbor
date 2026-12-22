# pgarbor-cli: line editing in the interactive shell

`contracts/crates/pgarbor-cli.md` lists the crate's dependencies. Add `rustyline` 19 (default
features off, `with-file-history` only). It is used only when `shell` reads from a terminal and
writes to one with `TERM` other than `dumb`; `-c`, `-f` and piped input are unchanged.

- History: `$PGARBOR_HISTORY`, else `~/.pgarbor_history`; an empty variable disables the file.
- A non-empty `NO_COLOR` disables highlighting.
- `pgarbor::lex` re-exports `pgarbor_sql::lex`, token spans from the parser's own tokenizer.
