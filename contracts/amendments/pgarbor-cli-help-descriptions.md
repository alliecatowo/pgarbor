# pgarbor-cli: help descriptions for every subcommand

Status: accepted with the feat-cli lane.

## Problem

`pgarbor branch --help` showed "Just `--db` (branch administration commands
name the branch positionally)" as the description of seven subcommands
(create, list, rename, delete, reset, compare, set-default). `pgarbor branch
snapshot --help` showed "`pgarbor branch snapshot ...`" as the description of
the `snapshot` command. clap uses the `///` doc comment of a flattened argument
struct as the description of any subcommand that flattens it and has no doc of
its own.

## Change

- Every subcommand that lacked a description now has its own `///` line:
  branch create, list, rename, delete, reset, compare, snapshot, and
  snapshot create, list, drop.
- Doc comments on the shared flag structs (`TargetFlags`, `DbFlag`,
  `ServeOpts`, `BranchTarget`) and on the `SnapshotCommand` enum are plain
  `//` comments, so they never become help text.
- No flag, argument, or behavior changed.

## Test

`crates/pgarbor-cli/tests/help_descriptions.rs` walks the whole clap command
tree and fails if a subcommand has no description, an empty description, or
shares a description with a sibling.

Descriptions are unique across the whole command tree, not only among siblings, and are one paragraph
each. `branch resolve` replaces the shared `--db` text with its own through `mut_arg`, because clap
ignores a doc comment on a flattened field. The shell's `\?` lists every supported backslash command.
The argv grammar is unchanged.
