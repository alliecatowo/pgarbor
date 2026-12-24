# Amendment: shell and exec extras (issue 146)

Status: landed with p17-sugar-tools.

## Change

- `cli::ExecArgs` gains `watch: Option<f64>` (`--watch SECONDS`). Without it, `exec` is unchanged.
- `cli::FormatArg` is unchanged. The shell keeps its output format in `ShellSettings::format:
  Option<FormatArg>`; `None` means the format the caller chose (`exec --format`, or the table form
  of `shell`), so output with no extra used is byte-for-byte what it was.
- `ShellSettings` gains `format`, `last_sql` and `last_result`. `last_sql` and `last_result` are
  set by `cmd::shell_tools::remember` for each statement the shell runs (not for COPY data).
- `cmd::shell::process_items` becomes `pub(crate)` so the extras can run SQL text through the same
  path as typed input.
- `render::rows_to_json` is extracted from the JSON branch of `print_result`; the output is the same.
- `signals::guard()` routes SIGINT/SIGTERM/SIGHUP to the shutdown flag only while the guard lives.
  `signals::pause()` sleeps in short steps and returns early on shutdown. `install()` is unchanged.
- New meta-commands in `cmd::shell_tools` (dispatched by one line in `shell_meta::run_meta`):
  `\e`, `\ef`, `\save`, `\run`, `\saved`, `\watch`, `\export`; `\csv` and `\pset format`
  live with the other display options in `cmd::shell_display`.
  - `\e` and `\ef` need a terminal on standard input and run the edited text.
  - Saved queries live in `$PGARBOR_QUERIES`, else `queries.json` beside the configuration file.
  - `\export` writes CSV or JSON by extension and asks before replacing a file; without a terminal it
    refuses.
  - `\pset format csv` typed in the shell prints CSV by psql's rules; `--format csv` is unchanged.

Nothing here changes what the server answers.
