# pgarbor-types: `unicode-normalization` dependency

`normalize()` and `IS NORMALIZED` need the Unicode decomposition and combining-class tables.
`pgarbor-types` now depends on `unicode-normalization =0.1.25` (pure Rust, `no_std`, builds for
wasm32). The crate carries Unicode 17; PostgreSQL 18.6 is on Unicode 16. Unassigned code points are
treated as inert starters using the 16.0 assigned ranges recorded from PostgreSQL, which together
with Unicode's normalization stability policy gives PostgreSQL's results.
