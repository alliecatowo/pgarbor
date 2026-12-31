//! Filesystem loading and atomic persistence for `postgresql.conf` / `postgresql.auto.conf`
//! (extracted from `config_file.rs`).
use std::path::{Path, PathBuf};

use pgarbor_common::{PgError, Result, SqlState};

use super::{
    format_auto_conf, parse_lines, parse_settings_only, ConfigDirective, ConfigEntry, ConfigSource,
    LoadedConfig, ParsedLine, MAX_INCLUDE_DEPTH,
};

/// Load `postgresql.conf` (expanding `include*` directives recursively).
pub fn load_file(path: &Path, source: ConfigSource) -> Result<Vec<ConfigEntry>> {
    let mut entries = Vec::new();
    load_file_recursive(path, source, 0, &mut entries)?;
    Ok(entries)
}

/// Load `postgresql.conf` + `postgresql.auto.conf` from `data_dir` with optional `-c` overrides.
pub fn load_data_dir(
    data_dir: &Path,
    config_file_override: Option<&Path>,
    cli_overrides: &[(String, String)],
) -> Result<LoadedConfig> {
    let main_path = match config_file_override {
        Some(p) => p.to_path_buf(),
        None => data_dir.join("postgresql.conf"),
    };
    let main_entries = if main_path.exists() {
        load_file(&main_path, ConfigSource::MainFile)?
    } else if config_file_override.is_some() {
        return Err(PgError::new(
            SqlState::CONFIG_FILE_ERROR,
            format!("configuration file \"{}\" does not exist", main_path.display()),
        ));
    } else {
        Vec::new()
    };

    let auto_path = data_dir.join("postgresql.auto.conf");
    let auto_entries = if auto_path.exists() {
        let text = std::fs::read_to_string(&auto_path)
            .map_err(|e| PgError::io("read postgresql.auto.conf", &e))?;
        parse_settings_only(&text, &auto_path.display().to_string(), ConfigSource::AutoConf)?
    } else {
        Vec::new()
    };

    let cli_entries = cli_overrides
        .iter()
        .enumerate()
        .map(|(idx, (name, value))| ConfigEntry {
            name: name.clone(),
            value: value.clone(),
            file: "<command line>".to_string(),
            line: idx + 1,
            source: ConfigSource::CommandLine,
        })
        .collect();

    Ok(LoadedConfig::from_layers(main_entries, auto_entries, cli_entries))
}

/// Atomically persist `entries` to `postgresql.auto.conf`.
pub fn write_auto_conf(path: &Path, entries: &[(String, String)]) -> Result<()> {
    use std::io::Write as _;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("postgresql.auto.conf");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    let content = format_auto_conf(entries);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let res = opts
        .open(&tmp_path)
        .and_then(|mut f| f.write_all(content.as_bytes()).and_then(|()| f.sync_all()));
    if let Err(err) = res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(PgError::io("write postgresql.auto.conf", &err));
    }
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(PgError::io("rename postgresql.auto.conf", &err));
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Update `postgresql.auto.conf` for `ALTER SYSTEM SET`, `RESET`, or `RESET ALL`.
pub fn alter_auto_conf_file(path: &Path, name: Option<&str>, value: Option<&str>) -> Result<Vec<(String, String)>> {
    let mut pairs: Vec<(String, String)> = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| PgError::io("read postgresql.auto.conf", &e))?;
        parse_settings_only(&text, &path.display().to_string(), ConfigSource::AutoConf)?
            .into_iter()
            .map(|e| (e.name, e.value))
            .collect()
    } else {
        Vec::new()
    };
    match (name, value) {
        (None, _) => pairs.clear(),
        (Some(n), None) => pairs.retain(|(k, _)| !k.eq_ignore_ascii_case(n)),
        (Some(n), Some(v)) => {
            pairs.retain(|(k, _)| !k.eq_ignore_ascii_case(n));
            pairs.push((n.to_string(), v.to_string()));
        }
    }
    write_auto_conf(path, &pairs)?;
    Ok(pairs)
}

fn load_file_recursive(path: &Path, source: ConfigSource, depth: usize, out: &mut Vec<ConfigEntry>) -> Result<()> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(PgError::new(
            SqlState::CONFIG_FILE_ERROR,
            format!("could not open configuration file \"{}\": maximum nesting depth exceeded", path.display()),
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| {
        PgError::new(
            SqlState::CONFIG_FILE_ERROR,
            format!("could not open configuration file \"{}\": {e}", path.display()),
        )
    })?;
    let base_dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let parsed = parse_lines(&text, &path.display().to_string(), source)?;
    for item in parsed {
        match item {
            ParsedLine::Setting(entry) => out.push(entry),
            ParsedLine::Directive { directive, .. } => match directive {
                ConfigDirective::Include(target) => {
                    let target_path = resolve_include_path(base_dir, &target);
                    load_file_recursive(&target_path, ConfigSource::IncludedFile, depth + 1, out)?;
                }
                ConfigDirective::IncludeIfExists(target) => {
                    let target_path = resolve_include_path(base_dir, &target);
                    if target_path.exists() {
                        load_file_recursive(&target_path, ConfigSource::IncludedFile, depth + 1, out)?;
                    }
                }
                ConfigDirective::IncludeDir(target) => {
                    let dir_path = resolve_include_path(base_dir, &target);
                    let mut files = Vec::new();
                    let entries = std::fs::read_dir(&dir_path).map_err(|e| {
                        PgError::new(
                            SqlState::CONFIG_FILE_ERROR,
                            format!("could not open configuration directory \"{}\": {e}", dir_path.display()),
                        )
                    })?;
                    for dir_entry in entries {
                        let entry = dir_entry.map_err(|e| PgError::io("read include_dir", &e))?;
                        let name = entry.file_name();
                        let Some(name_str) = name.to_str() else { continue };
                        if name_str.starts_with('.') || !Path::new(name_str).extension().is_some_and(|e| e == "conf") {
                            continue;
                        }
                        let p = entry.path();
                        if p.is_file() {
                            files.push((name_str.to_string(), p));
                        }
                    }
                    // PostgreSQL sorts include_dir filenames in ASCII byte order.
                    files.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
                    for (_, file_path) in files {
                        load_file_recursive(&file_path, ConfigSource::IncludedFile, depth + 1, out)?;
                    }
                }
            },
        }
    }
    Ok(())
}

fn resolve_include_path(base_dir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}
