## Refresh the compatibility explorer

Run `mise run compatibility` from a clean engine checkout. The task builds the native CLI and embedded runner, compares the full corpus with the recorded PostgreSQL results and checks every case against the harness summary. It writes the public report under `console/app/(site)/compatibility/`. Keep raw ledgers in the printed output directory. The site never needs a live oracle or access to the test runner.

Review changed outcomes, update the dated comparisons in the compatibility guide and parity tracker, and run `mise run site`. A complete report can include failing cases. Do not replace reference output to improve a score.
