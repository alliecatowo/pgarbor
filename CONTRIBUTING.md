# Contributing to PGArbor

Thanks for your interest. PGArbor is pre-release and maintained by one person, so
small, focused pull requests with a clear description are the easiest to review.

## Before you start

- Search [existing issues](https://github.com/alliecatowo/pgarbor/issues) first. For anything larger
  than a bug fix, open an issue to discuss the approach before writing code.
- Security problems go through [SECURITY.md](SECURITY.md), not public issues.
- By participating you agree to the [Code of Conduct](CODE_OF_CONDUCT.md).

## Development setup

Use [mise](https://mise.jdx.dev/) from the repository root. It reads the Rust version from `rust-toolchain.toml` and the other development tools from `mise.toml`. Run `mise tasks` for available commands.

```sh
git clone https://github.com/alliecatowo/pgarbor.git
cd pgarbor
mise install
mise run test
```

For a focused run, use `mise run test rust` or `mise run test platform`. The platform suite covers Go, MCP and the team console.

The compatibility harness in `harness/` compares results against a pinned PostgreSQL 18; see the README and `docs/` for how to run it. Please do not edit recorded expectations to make a case pass.

## Making a change

1. Fork the repository and branch from `main`.
2. Keep the change focused; unrelated clean-ups belong in a separate PR.
3. Add or update tests for behaviour you change.
4. Run the checks above locally. CI runs the same checks and must pass before merge.
5. Update documentation in the same PR when behaviour or usage changes.
6. Open a pull request and fill in the template.

Commit messages should say what changed and why. [Conventional Commits](https://www.conventionalcommits.org/)
prefixes (`fix:`, `feat:`, `docs:`, `ci:`) are welcome but not required.

## Licence

New first-party work is under the [PolyForm Small Business License 1.0.0](LICENSE). Submit only work you can license on those terms. Identify third-party material and retain its notices. See [licensing](LICENSING.md) for the earlier grants. Separate permission is needed before offering contributed work under additional commercial terms.

### Check PostgreSQL behavior

Run `./check cmd-begin` from the repository root to compare one family against
the recorded PostgreSQL results. Supply several family names to check them
together, or run `./check` for the whole corpus. Family names are directories
under `tests/cases`. A nonzero exit means a case did not pass or the check
could not run. The command prints a fresh results directory under
`target/checks` and never records expected results.

The check works offline with the project Rust dependencies and the frozen
Python environment cached. It uses mise and uv on a developer checkout, or
the private tools in a provisioned Paperclip workspace.
