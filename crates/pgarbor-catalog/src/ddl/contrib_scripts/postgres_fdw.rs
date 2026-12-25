//! Objects of the `postgres_fdw` extension as PostgreSQL 18.7 catalogs record them
//! (`contrib/postgres_fdw/postgres_fdw--1.0.sql`, `--1.0--1.1.sql`, `--1.1--1.2.sql`).
//!
//! Unregistered in this unit — wire into `contrib_scripts/mod.rs` and `contrib.rs`
//! (see unit `registrations`).

use super::super::contrib::{f, f_defaults, Script};

/// Version indices: 0 = `"1.0"`, 1 = `"1.1"`, 2 = `"1.2"` (PG 18.7 default).
pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 2),
        types: &[],
        functions: &[
            f(
                "postgres_fdw_handler",
                &[],
                "fdw_handler",
                false,
                "postgres_fdw_handler",
                false,
                b'v',
                true,
                b'u',
            ),
            f(
                "postgres_fdw_validator",
                &[("_text", "", b'i'), ("oid", "", b'i')],
                "void",
                false,
                "postgres_fdw_validator",
                false,
                b'v',
                true,
                b'u',
            ),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (1, 1),
        types: &[],
        functions: &[
            f(
                "postgres_fdw_get_connections",
                &[("text", "server_name", b'o'), ("bool", "valid", b'o')],
                "record",
                true,
                "postgres_fdw_get_connections",
                false,
                b'v',
                true,
                b'r',
            ),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (1, 2),
        types: &[],
        functions: &[
            f(
                "postgres_fdw_disconnect",
                &[("text", "", b'i')],
                "bool",
                false,
                "postgres_fdw_disconnect",
                false,
                b'v',
                true,
                b'r',
            ),
            f(
                "postgres_fdw_disconnect_all",
                &[],
                "bool",
                false,
                "postgres_fdw_disconnect_all",
                false,
                b'v',
                true,
                b'r',
            ),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (2, 2),
        types: &[],
        functions: &[
            f_defaults(
                "postgres_fdw_get_connections",
                &[
                    ("bool", "check_conn", b'i'),
                    ("text", "server_name", b'o'),
                    ("text", "user_name", b'o'),
                    ("bool", "valid", b'o'),
                    ("bool", "used_in_xact", b'o'),
                    ("bool", "closed", b'o'),
                    ("int4", "remote_backend_pid", b'o'),
                ],
                &["false"],
                "record",
                true,
                "postgres_fdw_get_connections_1_2",
                false,
                b'v',
                true,
                b'r',
            ),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
];

/// SQL statements to run after creating the functions (register in `contrib.rs`).
#[allow(dead_code)]
pub(crate) static SQL: &[&str] = &[
    "CREATE FOREIGN DATA WRAPPER postgres_fdw HANDLER postgres_fdw_handler VALIDATOR postgres_fdw_validator",
];
