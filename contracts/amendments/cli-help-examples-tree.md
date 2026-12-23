# Amendment: help examples, first-run guide, next-step lines, branch tree

Status: p17-sugar-help (issue 146).

## Change

1. **Examples in `--help`.** Every command and nested subcommand has an `Examples:` block in its
   `after_help` (`crates/pgarbor-cli/src/cli.rs`). Each example line starts with `pgarbor ` and
   parses with the grammar; a unit test checks every one. Clap shows the block in `-h` and `--help`.
2. **Man pages carry the same examples.** `pgarbor man` and `pgarbor man --out-dir DIR` render the
   `Examples:` block as an `EXAMPLES` section (`.nf`, one line per example), from the same
   `after_help` text as `--help`.
3. **Website reference.** There is no site in this repository yet (issue 144 plans one). The site
   is meant to take its command reference from the same clap grammar: `pgarbor man --out-dir DIR` (one page per command, with
   EXAMPLES), or the `--help` text. Nothing else keeps a second copy of the examples, so the site
   and the terminal cannot drift apart.
4. **First run.** Bare `pgarbor` on a terminal prints a guide to stdout: the `.pga` files in the
   current folder and the next command to run (`init` or `shell`). It exits 0 as clap's
   missing-subcommand path did. A pipe or file gets clap's usage text, byte for byte as before.
5. **Next-step lines.** `init` (when it creates a file) and a successful `import` end with
   `Next: pgarbor shell FILE` (import adds `--branch BRANCH`) only on a terminal. Never with
   `--json` or `--quiet`, and never on a pipe or file. `Ctx::with_sinks` is never a terminal.
6. **`branch list --tree`.** A new flag (conflicts with `--space`) draws the branches as a tree of
   their parents, one line per branch: `*` marks the default branch, `[served]` a served branch and
   `[deleted]` a retained deleted branch (with `--all`). A branch whose parent is not listed is a
   root. Glyphs are Unicode box drawing only on a terminal with a UTF-8 locale (`LC_ALL`, then
   `LC_CTYPE`, then `LANG`); otherwise ASCII (`|--`, `` `-- ``, `|   `). `--json` output is unchanged.
   `BranchOp::List` gains `tree` with `#[serde(default)]`, so an older serving process still reads it.

## Unchanged

Every other plain output: the table of `branch list`, `--json` documents, and all piped or file
output of the commands above, apart from the help and man text that now includes the examples.
