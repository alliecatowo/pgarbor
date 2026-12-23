# Amendment: the shell reading a pipe, `-f` or `-c` prints and exits as psql does

Status: proposed with p17 (tried and repaired).

## Change

- Aligned and expanded tables follow psql's `print.c` byte for byte: the trailing header space, the
  empty line after each table, `+` on the lines of a multi-line cell, the record lines of `\x`.
  `render_aligned` (the tool's own listings) has no trailing empty line.
- `shell` with a pipe or `-f` goes on after an error and exits 0, or 3 with `ON_ERROR_STOP`. `-f` and `\i`
  prefix messages with `psql:FILE:LINE: `. `-c` sends its string as one query and exits 1 on an error.
  This replaces "operation failed (SQL error) = 1" for `shell`; `exec` keeps it.
- A statement is sent with its `;` and without the comment lines before it. Errors print
  `LINE`/caret (cut and placed as libpq does) before `DETAIL` and `HINT`.
- `\timing` prints on stdout. `COPY ... TO STDOUT` prints no `COPY n`.
- `\d`, `\dt`, `\di`, `\dv`, `\ds`, `\dn`, `\l` follow psql's `describe.c`.
- At a prompt Ctrl-C cancels the running statement, and a pager keeps Ctrl-C to itself.
- `dump` writes the owners and privileges of schemas and functions, and refuses column grants on views.
- `Ctx` gains `at` (the script position of messages) and `failed`.
