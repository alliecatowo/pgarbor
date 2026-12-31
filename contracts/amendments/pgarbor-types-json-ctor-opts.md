# Amendment: `pgarbor_types::json::build::sql_json_constructor` Options Struct

- **Date:** 2026-12-31 (Wave 100)
- **Crate:** `pgarbor-types` (public API), caller in `pgarbor-exec`
- **Reason:** Enable `clippy::fn_params_excessive_bools = "deny"` across the workspace without `#[allow]` and eliminate positional boolean-flag confusion at call sites.

## Change

Replaced the four trailing positional `bool` parameters of `pgarbor_types::json::build::sql_json_constructor` with a `Copy` struct `JsonCtorOptions`:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonCtorOptions {
    pub object: bool,
    pub absent: bool,
    pub unique: bool,
    pub jsonb: bool,
}

pub fn sql_json_constructor(
    args: &[Datum],
    ctx: &FuncCtx,
    opts: JsonCtorOptions,
) -> Result<Datum>
```

`JsonCtorOptions` is re-exported alongside `sql_json_constructor` from `pgarbor_types::json::build`.

## Callers Updated

- `crates/pgarbor-exec/src/eval_json_ctor.rs`
- `crates/pgarbor-types/src/json/build_tests.rs`

No binary format, SQL behavior, or external C/FFI/SDK contract changes.
