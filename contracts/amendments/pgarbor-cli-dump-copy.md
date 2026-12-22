# pgarbor-cli: `dump --copy`

`dump --copy` (CLI-26, CLI-27) writes table data as `COPY ... FROM stdin` blocks, taken from
`COPY ... TO STDOUT` through the API memory channel. It replaces the notes in
`contracts/crates/pgarbor-cli.md` that list `dump --copy` as unsupported.
