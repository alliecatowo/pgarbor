//! The registry of native libraries: what `LANGUAGE C` functions and `LOAD` find.
//!
//! PostgreSQL loads a shared object and looks a symbol up in it. PGArbor has no loadable code, so a
//! "library" here is Rust code that the program registers under a name. The executor's call
//! signatures are in `pgarbor_exec::native`; this crate only holds the names, because the binder and
//! the catalog are below the executor. With nothing registered (the normal build), `LANGUAGE C`
//! stays 0A000 SQL-37. Loading real C extensions would attach here too (issue 136).

use std::any::Any;
use std::sync::{Mutex, PoisonError};

use pgarbor_common::{PgError, Result, SqlState};

/// One function of a library; `pgarbor_exec::native::NativeFunction` in practice.
pub type Symbol = &'static (dyn Any + Send + Sync);

pub struct Library {
    /// The file name without directory and suffix.
    pub name: &'static str,
    pub symbol: fn(&str) -> Option<Symbol>,
}

static LIBRARIES: Mutex<Vec<&'static Library>> = Mutex::new(Vec::new());

fn libraries() -> std::sync::MutexGuard<'static, Vec<&'static Library>> {
    LIBRARIES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Make `library` loadable by every database of this process.
pub fn register(library: &'static Library) {
    let mut all = libraries();
    if !all.iter().any(|l| l.name == library.name) {
        all.push(library);
    }
}

/// Whether this program has any native library at all.
pub fn any() -> bool {
    !libraries().is_empty()
}

/// Whether `file` is a bundled module that users may declare functions of, and the symbols it has.
/// `tablefunc` is meant to be used so: `crosstab` with a row type of one's own.
pub fn bundled(file: &str) -> Option<&'static [&'static str]> {
    (file.strip_prefix("$libdir/").unwrap_or(file) == "tablefunc")
        .then_some(&["normal_rand", "crosstab", "crosstab_hash", "connectby_text", "connectby_text_serial"])
}

/// The registered library a file name means: `name` or `name.so`, alone, under `$libdir`, or in a
/// directory that exists.
pub fn library(file: &str) -> Option<&'static Library> {
    let path = file.strip_prefix("$libdir/").unwrap_or(file);
    let (dir, base) = match path.rsplit_once('/') {
        Some((dir, base)) => (Some(dir), base),
        None => (None, path),
    };
    if dir.is_some_and(|d| !std::path::Path::new(d).is_dir()) {
        return None;
    }
    let stem = base.strip_suffix(".so").unwrap_or(base);
    libraries().iter().copied().find(|l| l.name == stem)
}

/// PG `load_external_function`: the function `symbol` of the library `file`.
pub fn function(file: &str, symbol: &str) -> Result<Symbol> {
    let Some(library) = library(file) else {
        // A real shared object (a file, or a module of an extension) cannot be loaded here.
        let real = crate::ddl::ext_misc::is_contrib_extension(file.strip_prefix("$libdir/").unwrap_or(file))
            || (file.starts_with('/') && std::path::Path::new(file).exists());
        return Err(if real {
            PgError::unimplemented("SQL-37", "C language functions")
        } else {
            PgError::new(SqlState::UNDEFINED_FILE, format!("could not access file \"{file}\": No such file or directory"))
        });
    };
    (library.symbol)(symbol).ok_or_else(|| {
        PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not find function \"{symbol}\" in file \"{file}\""))
    })
}
