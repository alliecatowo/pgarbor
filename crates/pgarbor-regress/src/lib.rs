//! PostgreSQL's C test library, `src/test/regress/regress.c`, written again for PGArbor's values. It
//! stands in for the shared object its regression files load; it is not support for C, and only the
//! `regress-library` feature compiles it in.
//!
//! Left out, because there is nothing here they could truthfully do: `regress_setenv` and `wait_pid`
//! (the server has no processes of its own, and only PostgreSQL's TAP tests call them), `test_relpath`
//! (checks a C buffer size), and `test_pg_locale_apis` (PostgreSQL's locale C API).

mod encoding;
mod tuples;
mod types;
mod values;

use pgarbor_catalog::native::{Library, Symbol};
use pgarbor_exec::native::NativeFunction;

static LIBRARY: Library = Library { name: "regress", symbol };

/// Make `CREATE FUNCTION ... AS '.../regress.so', 'symbol' LANGUAGE C` and `LOAD` find the library.
pub fn register() {
    pgarbor_exec::native::register(&LIBRARY);
    types::register();
}

macro_rules! symbols {
    ($($name:literal => $kind:ident($function:path),)*) => {
        fn symbol(name: &str) -> Option<Symbol> {
            match name {
                $($name => {
                    static FUNCTION: NativeFunction = NativeFunction::$kind($function);
                    Some(&FUNCTION)
                })*
                _ => None,
            }
        }
    };
}

symbols! {
    "binary_coercible" => Value(values::binary_coercible),
    "expanded_record_field_text" => Value(tuples::expanded_record_field_text),
    "expanded_record_identity" => Value(tuples::expanded_record_identity),
    "expanded_record_info" => Value(tuples::expanded_record_info),
    "get_environ" => Value(values::get_environ),
    "int44in" => Value(types::int44in),
    "int44out" => Value(types::int44out),
    "interpt_pp" => Value(values::interpt_pp),
    "is_catalog_text_unique_index_oid" => Value(values::is_catalog_text_unique_index_oid),
    "make_tuple_indirect" => Value(tuples::make_tuple_indirect),
    "make_tuple_unversioned" => Value(tuples::make_tuple_unversioned),
    "overpaid" => Value(values::overpaid),
    "pt_in_widget" => Value(values::pt_in_widget),
    "reverse_name" => Value(values::reverse_name),
    "test_atomic_ops" => Value(values::test_atomic_ops),
    "test_bytea_to_text" => Value(encoding::test_bytea_to_text),
    "test_canonicalize_path" => Value(values::test_canonicalize_path),
    "test_enc_conversion" => Value(encoding::test_enc_conversion),
    "test_enc_setup" => Value(encoding::test_enc_setup),
    "test_fdw_handler" => Value(values::test_fdw_handler),
    "test_mblen_func" => Value(encoding::test_mblen_func),
    "test_opclass_options_func" => Value(values::nothing),
    "test_pg_locale_apis" => Value(values::test_pg_locale_apis),
    "test_pglz_compress" => Value(values::test_pglz_compress),
    "test_pglz_decompress" => Value(values::test_pglz_decompress),
    // PostgreSQL checks the size of its fixed path buffer; PGArbor builds paths in growable strings.
    "test_relpath" => Value(values::nothing),
    // The planner asks no support function of a user, so a call has nothing to answer.
    "test_support_func" => Value(values::nothing),
    "test_text_to_bytea" => Value(encoding::test_text_to_bytea),
    "test_text_to_wchars" => Value(encoding::test_text_to_wchars),
    "test_valid_server_encoding" => Value(encoding::test_valid_server_encoding),
    "test_wchars_to_text" => Value(encoding::test_wchars_to_text),
    "trigger_return_old" => Trigger(values::trigger_return_old),
    "widget_in" => Value(types::widget_in),
    "widget_out" => Value(types::widget_out),
}
