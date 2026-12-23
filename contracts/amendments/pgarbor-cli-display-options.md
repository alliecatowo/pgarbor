# Amendment: shell display options (\pset, \x auto, \a, \t, pager)

Status: proposed with p17-sugar-output.

## Change

- `table::Style` (new, CONTRACT in the code): the psql table options (`border`, `null`, `footer`,
  `tuples_only`, `unaligned`, `field_sep`, `expanded`). `Style::default()` is the plain output, which is
  byte for byte what `render_aligned` printed before.
- `table::render(&Table, &Style, columns)` picks expanded, unaligned or aligned output. `render_aligned`,
  `render_expanded` and `render_csv` keep their signatures.
- `table::display_width` counts terminal columns (East Asian wide characters 2, combining marks 0) instead of
  `chars().count()`. This matches psql's column alignment; ASCII output is unchanged.
- `display` (new module): `Display { style, pager, columns }`, `PagerMode { On (default), Off, Always }`,
  `terminal_size()` (TIOCGWINSZ on stdout, only when stdout is a terminal), `emit()` (writes result lines, or
  pipes them to `$PGARBOR_PAGER` / `$PAGER` / `less -FRSX` through `sh -c` when the pager mode asks).
- `ShellSettings.expanded: bool` is replaced by `ShellSettings.display: Display`. `\x` keeps its toggle and
  gains `on|off|auto`; `\timing` gains `on|off`; `\a`, `\t` and `\pset` are new (`cmd::shell_display`).
- `render::print_result_with` prints a statement with a `Display`; `print_result` is `print_result_with`
  with `Display::plain()`, so `exec`, `dump` and every non-shell caller are unchanged.

## Compatibility

- Piped and redirected output with default settings is unchanged. The pager and `\x auto` width only act when
  stdout is a terminal; `\x auto` never expands when the width is unknown.
- Script mode (`shell -f`, `shell -c`) now honours `\pset`, `\x` and `\a` as psql does.
- `\pset wrapped` and the other psql formats, linestyle and unicode borders are refused by name, not ignored.
