# Amendment: completion of branch names and .pga files, configuration file, startup file

Status: landed with p17-sugar-config.

## Change

- `pgarbor completions <shell>` scripts gain value completion on top of the static clap script: branch
  names after `-b`, `--branch`, `--from` and `--to-branch`, and `.pga` files and folders after `--db`.
  The static part of each script is unchanged, so the existing markers still hold.
- A hidden subcommand, `pgarbor complete-values <branches|files> [--db FILE] [PREFIX]`, prints one
  candidate per line for the scripts. It never fails: a missing database prints nothing and exits 0.
  It is hidden from `--help` and from `pgarbor man`. Its name has no leading underscore: clap_complete's
  bash generator cannot build a script for such a subcommand name.
- No new crate. `toml_edit` (already in `Cargo.lock`, version 0.25.17) reads the configuration file.
- Configuration file `config.toml` (`$PGARBOR_CONFIG`, else `$XDG_CONFIG_HOME/pgarbor/config.toml`, else
  `~/.config/pgarbor/config.toml`) and startup file `~/.pgarborrc` (`$PGARBORRC`) are read only when the
  interactive shell starts on a terminal. Scripted and piped runs do not read them, so their output is
  unchanged. Settings: `timing`, `expanded`, `theme` (`dark` or `light`), `history_size`, `pager`
  (`on`, `off`, `always`), `null`. `\save` keeps its queries beside this file, in `queries.json`. A bad file
  prints a warning on stderr and the defaults apply.
