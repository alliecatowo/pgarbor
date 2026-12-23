# Amendment: pgarbor-cli color, progress and the `--color` flag (unit p17-sugar-color, issue 146)

Status: proposed. Touches the frozen grammar in `crates/pgarbor-cli/src/cli.rs` and the `Ctx` interface.

## Grammar
* New global option `--color auto|always|never` (default `auto`), value name `WHEN`.
* Nothing else in argv changes. Plain output is unchanged when the option is not given and the
  output is not a terminal.

## Rule (`crates/pgarbor-cli/src/style.rs`, the only place that decides)
* `always` / `never` decide alone. `auto` colors a stream only when it is a terminal, `NO_COLOR`
  is unset or empty, `TERM` is not `dumb`, and (Windows) the console accepts ANSI sequences.
* Colored: help and usage (clap styles), `ERROR` / `FATAL` / `PANIC` / `WARNING` / `HINT` labels
  and `pgarbor: error:` on stderr, `+` / `-` / `~` lines of `branch diff`, the only-in-a / only-in-b /
  changed sample lines of `branch compare`, the line editor in `shell`.
* Not colored: table cells of `branch compare` (the aligned renderer measures plain text).

## Progress
* `Ctx::progress` draws one line on stderr, at most every 200 ms, only when stderr is a terminal
  (and `TERM` is not `dumb`, and not `--quiet` / `--json`). `--color` does not switch it off.
* Only `import` reports progress. `compact` and `verify` are single engine calls with no progress
  hook; `dump` has no progress yet.

## Interface
* `Ctx::stdio` takes the `ColorWhen` (4th argument). `Ctx` has new public fields `color_out`,
  `color_err`, `progress`. `Ctx::with_sinks` leaves them all off, so explicit sinks stay plain.
* `line_edit::editor` takes `color: bool`.
* Dependency: `anstyle-query` (already in Cargo.lock through clap), Windows only.
