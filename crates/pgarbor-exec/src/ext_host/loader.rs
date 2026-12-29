//! Dynamic library path resolution and `LOAD` privilege gate matching PG 18.7 `dfmgr.c`.
//!
//! Rules:
//! - Expands `$libdir` macro in library names and `dynamic_library_path` entries.
//! - Rejects empty or unrecognized `$...` macros (`22023`) and empty path components (`22023`).
//! - Searches `dynamic_library_path` when the library name has no directory separator, appending the
//!   platform suffix (`.so` / `.dylib` / `.dll`) when needed.
//! - Reports missing files with SQLSTATE `58P01` and `could not access file "%s": %s`.
//! - Enforces `LOAD` privilege: non-superusers may load ONLY files inside `$libdir/plugins/`
//!   (`42501` otherwise, with traversal and symlink-escape protection).

use std::path::{Path, PathBuf};

use pgarbor_common::{PgError, Result, SqlState};

/// Dynamic library path settings used by [`resolve_library_path`] and [`check_load_privilege`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoaderConfig {
    pub libdir: PathBuf,
    pub dynamic_library_path: String,
    /// Must remain `false` unless an external `pgarbor-pg-host` binary is explicitly configured.
    pub host_configured: bool,
}

impl LoaderConfig {
    pub fn new(libdir: impl Into<PathBuf>, dynamic_library_path: impl Into<String>) -> Self {
        Self {
            libdir: libdir.into(),
            dynamic_library_path: dynamic_library_path.into(),
            host_configured: false,
        }
    }
}

/// Platform dynamic-library filename suffix matching PostgreSQL `DLSUFFIX`.
pub const fn platform_dlsuffix() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        ".dylib"
    }
    #[cfg(target_os = "windows")]
    {
        ".dll"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        ".so"
    }
}

const fn path_list_separator() -> char {
    #[cfg(windows)]
    {
        ';'
    }
    #[cfg(not(windows))]
    {
        ':'
    }
}

/// Environment variable that must equal `"1"` to opt in to out-of-process C extensions.
pub const ENV_ALLOW_UNSAFE_C_EXTENSIONS: &str = "PGARBOR_ALLOW_UNSAFE_C_EXTENSIONS";
/// Environment variable pointing to the `pgarbor-pg-host` executable.
pub const ENV_PG_HOST_BIN: &str = "PGARBOR_PG_HOST_BIN";

/// Return `Some(host_bin)` only when `PGARBOR_ALLOW_UNSAFE_C_EXTENSIONS=1` AND
/// `PGARBOR_PG_HOST_BIN` points to an existing regular file.
///
/// Strictly OFF (fail-closed) by default.
pub fn ext_host_enabled() -> Option<PathBuf> {
    let allow = std::env::var(ENV_ALLOW_UNSAFE_C_EXTENSIONS).ok();
    let host_bin = std::env::var(ENV_PG_HOST_BIN).ok();
    ext_host_enabled_from(allow.as_deref(), host_bin.as_deref())
}

/// Pure predicate behind [`ext_host_enabled`] (strictly requires `allow == Some("1")` and a
/// non-empty path to an existing, canonicalized, executable regular file).
pub fn ext_host_enabled_from(allow: Option<&str>, host_bin: Option<&str>) -> Option<PathBuf> {
    if allow != Some("1") {
        return None;
    }
    let bin = host_bin?.trim();
    if bin.is_empty() || bin.contains('\0') {
        return None;
    }
    let canonical = std::fs::canonicalize(Path::new(bin)).ok()?;
    let meta = std::fs::metadata(&canonical).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(canonical)
}

/// Fail closed with `0A000` when no external C-extension host binary is configured.
pub fn require_host_configured(config: &LoaderConfig) -> Result<()> {
    if config.host_configured {
        return Ok(());
    }
    Err(PgError::unimplemented(
        "EXT-01",
        "loading compiled C extensions requires an external pgarbor-pg-host binary",
    ))
}

/// Resolve a library name using `$libdir`, `dynamic_library_path`, and the platform suffix.
pub fn resolve_library_path(config: &LoaderConfig, name: &str) -> Result<PathBuf> {
    resolve_library_with_suffix(config, name, platform_dlsuffix(), path_list_separator())
}

/// Resolve a library name with an explicit dynamic library suffix and path-list separator.
pub fn resolve_library_with_suffix(
    config: &LoaderConfig,
    name: &str,
    suffix: &str,
    sep: char,
) -> Result<PathBuf> {
    if name.is_empty() || name.contains('\0') {
        return Err(could_not_access_file(name, "No such file or directory"));
    }

    if name.starts_with('$') {
        let expanded = expand_macro(name, &config.libdir, false)?;
        return pick_existing_file(name, Path::new(&expanded), suffix);
    }

    if has_dir_separator(name) {
        return pick_existing_file(name, Path::new(name), suffix);
    }

    if config.dynamic_library_path.is_empty() {
        return Err(could_not_access_file(name, "No such file or directory"));
    }

    let mut last_error: Option<String> = None;
    for component in config.dynamic_library_path.split(sep) {
        if component.is_empty() {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "zero-length component in parameter \"dynamic_library_path\"",
            ));
        }
        let dir = if component.starts_with('$') {
            expand_macro(component, &config.libdir, true)?
        } else {
            component.to_string()
        };
        let base = Path::new(&dir).join(name);
        match find_existing_candidate(&base, suffix) {
            Ok(found) => return Ok(found),
            Err(reason) => last_error = Some(reason),
        }
    }

    Err(could_not_access_file(
        name,
        last_error.as_deref().unwrap_or("No such file or directory"),
    ))
}

/// Enforce PostgreSQL's `LOAD` privilege check: non-superusers may load ONLY libraries residing
/// directly under `$libdir/plugins/` (rejecting `..` traversal and symlink escapes with `42501`).
pub fn check_load_privilege(
    config: &LoaderConfig,
    requested_name: &str,
    resolved_path: &Path,
    is_superuser: bool,
) -> Result<()> {
    if is_superuser {
        return Ok(());
    }
    let plugins_dir = config.libdir.join("plugins");
    let allowed = is_inside_plugins_dir(&plugins_dir, resolved_path);
    if allowed {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("access to library \"{requested_name}\" is not allowed"),
    )
    .with_hint("Non-superusers can only load libraries from $libdir/plugins/."))
}

fn expand_macro(input: &str, libdir: &Path, allow_bare: bool) -> Result<String> {
    let rest = input.strip_prefix('$').unwrap_or(input);
    let split_at = rest
        .find(|c| c == '/' || c == '\\')
        .unwrap_or(rest.len());
    let macro_name = &rest[..split_at];
    if macro_name.is_empty() || macro_name != "libdir" {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid macro name in dynamic library path: \"{input}\""),
        ));
    }
    let tail = &rest[split_at..];
    if !allow_bare && (tail.is_empty() || tail == "/" || tail == "\\") {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid macro name in dynamic library path: \"{input}\""),
        ));
    }
    let Some(libdir_str) = libdir.to_str() else {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "parameter \"$libdir\" is not valid UTF-8",
        ));
    };
    if libdir_str.is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "zero-length component in parameter \"dynamic_library_path\"",
        ));
    }
    Ok(format!("{libdir_str}{tail}"))
}

fn has_dir_separator(name: &str) -> bool {
    name.contains('/') || name.contains('\\')
}

fn pick_existing_file(requested: &str, base: &Path, suffix: &str) -> Result<PathBuf> {
    find_existing_candidate(base, suffix).map_err(|reason| could_not_access_file(requested, &reason))
}

fn find_existing_candidate(base: &Path, suffix: &str) -> std::result::Result<PathBuf, String> {
    let mut candidates = Vec::with_capacity(2);
    let already_suffixed = base
        .to_str()
        .is_some_and(|s| !suffix.is_empty() && s.ends_with(suffix));
    if already_suffixed {
        candidates.push(base.to_path_buf());
    } else {
        let mut with_suffix = base.as_os_str().to_os_string();
        with_suffix.push(suffix);
        candidates.push(PathBuf::from(with_suffix));
        candidates.push(base.to_path_buf());
    }

    for candidate in candidates {
        match std::fs::metadata(&candidate) {
            Ok(meta) if meta.is_file() => {
                return std::fs::canonicalize(&candidate)
                    .map_err(|_| "No such file or directory".to_string());
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    Err("No such file or directory".to_string())
}

fn is_inside_plugins_dir(plugins_dir: &Path, resolved_path: &Path) -> bool {
    let (Ok(canon_plugins), Ok(canon_target)) = (
        std::fs::canonicalize(plugins_dir),
        std::fs::canonicalize(resolved_path),
    ) else {
        return false;
    };
    canon_target.starts_with(&canon_plugins) && canon_target != canon_plugins
}

fn could_not_access_file(name: &str, reason: &str) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_FILE,
        format!("could not access file \"{name}\": {reason}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| PgError::internal(format!("mkdir failed: {e}")))?;
        }
        std::fs::write(path, b"mock")
            .map_err(|e| PgError::internal(format!("write failed: {e}")))?;
        Ok(())
    }

    #[test]
    fn resolves_libdir_and_platform_suffix_and_dynamic_path() -> Result<()> {
        let tmp = tempfile::tempdir().map_err(|e| PgError::internal(e.to_string()))?;
        let libdir = tmp.path().join("lib");
        let extra = tmp.path().join("extra");
        let so_path = libdir.join("hstore.so");
        let dylib_path = extra.join("custom.dylib");
        touch(&so_path)?;
        touch(&dylib_path)?;
        let canon_so = std::fs::canonicalize(&so_path)
            .map_err(|e| PgError::internal(e.to_string()))?;
        let canon_dylib = std::fs::canonicalize(&dylib_path)
            .map_err(|e| PgError::internal(e.to_string()))?;

        let cfg = LoaderConfig::new(
            &libdir,
            format!("$libdir:{}", extra.display()),
        );
        assert_eq!(
            resolve_library_with_suffix(&cfg, "$libdir/hstore", ".so", ':')?,
            canon_so
        );
        assert_eq!(
            resolve_library_with_suffix(&cfg, "hstore", ".so", ':')?,
            canon_so
        );
        assert_eq!(
            resolve_library_with_suffix(&cfg, "custom", ".dylib", ':')?,
            canon_dylib
        );
        assert_eq!(
            resolve_library_with_suffix(&cfg, "custom.dylib", ".dylib", ':')?,
            canon_dylib
        );
        Ok(())
    }

    #[test]
    fn rejects_empty_components_bad_macros_and_missing_files() -> Result<()> {
        let tmp = tempfile::tempdir().map_err(|e| PgError::internal(e.to_string()))?;
        let libdir = tmp.path().join("lib");
        std::fs::create_dir_all(&libdir).map_err(|e| PgError::internal(e.to_string()))?;

        let empty_comp = LoaderConfig::new(&libdir, "$libdir:");
        let Err(err) = resolve_library_with_suffix(&empty_comp, "nope", ".so", ':') else {
            return Err(PgError::internal("expected empty component error"));
        };
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.message, "zero-length component in parameter \"dynamic_library_path\"");

        let bad_macro = LoaderConfig::new(&libdir, "$unknown");
        let Err(err) = resolve_library_with_suffix(&bad_macro, "nope", ".so", ':') else {
            return Err(PgError::internal("expected bad macro error"));
        };
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert!(err.message.contains("invalid macro name"));

        let Err(err) = resolve_library_with_suffix(&bad_macro, "$other/mod", ".so", ':') else {
            return Err(PgError::internal("expected bad name macro error"));
        };
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);

        let valid = LoaderConfig::new(&libdir, "$libdir");
        let Err(err) = resolve_library_with_suffix(&valid, "missing_mod", ".so", ':') else {
            return Err(PgError::internal("expected missing file error"));
        };
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_FILE);
        assert_eq!(
            err.message,
            "could not access file \"missing_mod\": No such file or directory"
        );

        let Err(err) = resolve_library_with_suffix(&valid, "$libdir", ".so", ':') else {
            return Err(PgError::internal("expected bare $libdir rejection"));
        };
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        let Err(err) = resolve_library_with_suffix(&valid, "$libdir/", ".so", ':') else {
            return Err(PgError::internal("expected trailing-slash-only $libdir/ rejection"));
        };
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        Ok(())
    }

    #[test]
    fn enforces_plugins_gate_for_non_superusers() -> Result<()> {
        let tmp = tempfile::tempdir().map_err(|e| PgError::internal(e.to_string()))?;
        let libdir = tmp.path().join("lib");
        let plugin = libdir.join("plugins").join("auto_explain.so");
        let outside = libdir.join("hstore.so");
        touch(&plugin)?;
        touch(&outside)?;

        let cfg = LoaderConfig::new(&libdir, "$libdir");
        check_load_privilege(&cfg, "$libdir/plugins/auto_explain", &plugin, false)?;
        check_load_privilege(&cfg, "$libdir/hstore", &outside, true)?;

        let Err(err) = check_load_privilege(&cfg, "$libdir/hstore", &outside, false) else {
            return Err(PgError::internal("expected 42501 for non-superuser outside plugins/"));
        };
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        assert_eq!(err.message, "access to library \"$libdir/hstore\" is not allowed");

        let traversal = libdir.join("plugins").join("..").join("hstore.so");
        let Err(err) =
            check_load_privilege(&cfg, "$libdir/plugins/../hstore", &traversal, false)
        else {
            return Err(PgError::internal("expected 42501 for traversal escaping plugins/"));
        };
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

        // Fail closed when canonicalize fails (missing target or missing plugins dir).
        let ghost_plugin = libdir.join("plugins").join("does_not_exist.so");
        let Err(err) =
            check_load_privilege(&cfg, "$libdir/plugins/does_not_exist", &ghost_plugin, false)
        else {
            return Err(PgError::internal("expected 42501 when canonicalize fails on target"));
        };
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        let missing_cfg = LoaderConfig::new(tmp.path().join("no_such_lib"), "$libdir");
        let Err(err) = check_load_privilege(
            &missing_cfg,
            "$libdir/plugins/x",
            &tmp.path().join("no_such_lib").join("plugins").join("x.so"),
            false,
        ) else {
            return Err(PgError::internal("expected 42501 when canonicalize fails on plugins dir"));
        };
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

        let Err(unimpl) = require_host_configured(&cfg) else {
            return Err(PgError::internal("expected 0A000 when host is unconfigured"));
        };
        assert_eq!(unimpl.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        Ok(())
    }

    #[test]
    fn ext_host_opt_in_gate_is_strictly_off_by_default() -> Result<()> {
        let tmp = tempfile::tempdir().map_err(|e| PgError::internal(e.to_string()))?;
        let fake_bin = tmp.path().join("pgarbor-pg-host");
        touch(&fake_bin)?;
        let bin_str = fake_bin.to_string_lossy().to_string();
        let missing_bin = tmp.path().join("does-not-exist").to_string_lossy().to_string();

        // Missing or non-"1" opt-in flag must always refuse.
        assert_eq!(ext_host_enabled_from(None, None), None);
        assert_eq!(ext_host_enabled_from(None, Some(&bin_str)), None);
        assert_eq!(ext_host_enabled_from(Some("0"), Some(&bin_str)), None);
        assert_eq!(ext_host_enabled_from(Some("true"), Some(&bin_str)), None);
        assert_eq!(ext_host_enabled_from(Some("yes"), Some(&bin_str)), None);

        // Opt-in flag without a valid existing binary must also refuse.
        assert_eq!(ext_host_enabled_from(Some("1"), None), None);
        assert_eq!(ext_host_enabled_from(Some("1"), Some("")), None);
        assert_eq!(ext_host_enabled_from(Some("1"), Some("   ")), None);
        assert_eq!(ext_host_enabled_from(Some("1"), Some(&missing_bin)), None);

        // Directory instead of regular file must refuse.
        let dir_str = tmp.path().to_string_lossy().to_string();
        assert_eq!(ext_host_enabled_from(Some("1"), Some(&dir_str)), None);

        // Non-executable regular file must refuse on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o644))
                .map_err(|e| PgError::internal(e.to_string()))?;
            assert_eq!(ext_host_enabled_from(Some("1"), Some(&bin_str)), None);
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| PgError::internal(e.to_string()))?;
        }

        // Explicit "1" + existing executable regular file returns canonical path.
        let expected = std::fs::canonicalize(&fake_bin)
            .map_err(|e| PgError::internal(e.to_string()))?;
        assert_eq!(ext_host_enabled_from(Some("1"), Some(&bin_str)), Some(expected));
        Ok(())
    }
}
