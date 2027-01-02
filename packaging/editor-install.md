# PGArbor editor and agent tools

Use this prerelease on disposable development files. Check the [license](https://github.com/alliecatowo/pgarbor/blob/main/LICENSING.md) before installing. These tools run locally. No hosted login is needed.

## Get the matching CLI

Download a CLI archive from the same tools release as your extension or plugin. The older standalone pre-alpha.5 release lacks migration checks and newer MCP options despite sharing a version number. Each tools archive contains a REVISION file identifying the source commit.

1. Download SHA256SUMS and the assets you need. Compare the output of `shasum -a 256 FILENAME` with the corresponding entry.
2. Extract `pgarbor-tools-darwin-arm64.tar.gz` on Apple Silicon or `pgarbor-tools-linux-x64.tar.gz` on Linux x64 into a new directory. Add the extracted pgarbor directory to PATH. On other platforms build from the tagged source with `mise run build`.
3. Verify that `pgarbor migrate check --help` and `pgarbor mcp --help` work. Use a fresh development file for your first check. Back up existing files before opening them with a different build.

## VS Code

Use **Extensions → Install from VSIX** and choose pgarbor.vsix. Alternatively run `code --install-extension pgarbor.vsix`. Set `pgarbor.binaryPath` to the absolute CLI path in machine settings if needed. Open a trusted project and run **PGArbor: Run SQL on Branch**. Migration checks use unsaved changes in the selected document.

## Claude Code and Codex

Install Node.js 22.12 or newer. Extract pgarbor-agents.zip into a new directory and keep its hidden folders. From the extracted pgarbor-tools directory, follow the [sample database setup](plugins/pgarbor/README.md) before starting your client. Check the selected database before granting agent access. The plugin starts in read-only mode.

For Codex, run these commands from the extracted marketplace root.

```sh
codex plugin marketplace add "$PWD"
codex plugin add pgarbor@pgarbor-tools
```

For Claude Code, run these commands from the same directory.

```sh
claude plugin marketplace add "$PWD"
claude plugin install pgarbor@pgarbor-tools
```

Restart the client and ask it to list branches. Review the [CLI skill](plugins/pgarbor/skills/pgarbor-cli/SKILL.md) and [MCP skill](plugins/pgarbor/skills/pgarbor-mcp/SKILL.md) before enabling any writes.
