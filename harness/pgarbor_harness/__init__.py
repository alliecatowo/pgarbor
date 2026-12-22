"""PGArbor verification harness: pinned PG18 oracle, case corpus, differential runner,
exact comparator, official-suite runners, minimizer and verifier self-tests.

Contract: contracts/crates/harness.md.
Importing this package needs only the stdlib (+ PyYAML for cases.loader); psycopg is imported
lazily inside runner/oracle functions.
"""

__version__ = "0.1.0"
