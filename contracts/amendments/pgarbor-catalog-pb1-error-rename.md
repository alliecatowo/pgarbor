# pgarbor-catalog-pb1-error-rename: rename `persist::pb1::Error` to `Pb1Error`

- catalog: `pgarbor_catalog::persist::pb1::Error` is renamed to `Pb1Error` to satisfy workspace-wide `clippy::error_impl_error = "deny"`.
- Zero references to `pb1::Error` existed outside `crates/pgarbor-catalog/src/persist/`; `std::error::Error`, `serde::ser::Error`, and `serde::de::Error` trait impls are unchanged.
