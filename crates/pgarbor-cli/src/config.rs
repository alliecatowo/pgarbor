//! The interactive shell's configuration file and startup file.
//!
//! The file is TOML at `$PGARBOR_CONFIG` (an empty value turns it off), else
//! `$XDG_CONFIG_HOME/pgarbor/config.toml`, else `~/.config/pgarbor/config.toml`. It is read only
//! when the interactive shell starts on a terminal, so piped and scripted output never depends on
//! it. A missing file means the defaults. A bad file, or a bad value, prints a warning and never
//! stops the shell. Known keys:
//!
//! - `timing` (bool, default false): time each statement, as `\timing` does.
//! - `expanded` (bool, default false): start with expanded output, as `\x` does.
//! - `theme` ("dark" or "light", default "dark"): the palette for highlighted SQL.
//! - `history_size` (1 to 100000, default 2000): how many entries the history keeps.
//! - `pager` ("on", "off" or "always", default "on"): as `\pset pager`.
//! - `null` (string, default empty): as `\pset null`.
//!
//! The queries of `\save` are kept beside it, in `queries.json` ([`queries_path`]).
//!
//! The startup file `~/.pgarborrc` (or `$PGARBORRC`, empty turns it off) holds SQL and backslash
//! commands that run once, before the first prompt of an interactive shell.
use std::path::PathBuf;

use toml_edit::DocumentMut;

use crate::display::PagerMode;

/// The default history length, the number the line editor always used before the file existed.
pub const DEFAULT_HISTORY_SIZE: usize = 2000;
/// The largest history length the file may ask for.
pub const MAX_HISTORY_SIZE: usize = 100_000;

/// The color palette for highlighted SQL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    /// For dark backgrounds (the default; the colors the shell always used).
    #[default]
    Dark,
    /// For light backgrounds: darker shades that stay readable on white.
    Light,
}

/// The settings the interactive shell starts with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub timing: bool,
    pub expanded: bool,
    pub theme: Theme,
    pub history_size: usize,
    pub pager: PagerMode,
    /// Text shown for NULL (`\pset null`).
    pub null: String,
}

impl Default for Config {
    fn default() -> Self {
        Config { timing: false, expanded: false, theme: Theme::Dark, history_size: DEFAULT_HISTORY_SIZE, pager: PagerMode::On, null: String::new() }
    }
}

/// Parse the text of a configuration file. Returns the settings and one warning per problem.
/// `source` names the file in the warnings. Pure: no I/O.
pub fn parse(text: &str, source: &str) -> (Config, Vec<String>) {
    let mut config = Config::default();
    let mut warnings = Vec::new();
    let doc = match text.parse::<DocumentMut>() {
        Ok(doc) => doc,
        Err(e) => {
            warnings.push(format!("could not read config file {source}: {e}; using the defaults"));
            return (config, warnings);
        }
    };
    for (name, item) in doc.iter() {
        match name {
            "timing" | "expanded" => match item.as_bool() {
                Some(value) if name == "timing" => config.timing = value,
                Some(value) => config.expanded = value,
                None => warnings.push(format!("config {source}: {name} must be true or false; ignored")),
            },
            "theme" => match item.as_str() {
                Some("dark") => config.theme = Theme::Dark,
                Some("light") => config.theme = Theme::Light,
                _ => warnings.push(format!("config {source}: theme must be \"dark\" or \"light\"; ignored")),
            },
            "history_size" => match item.as_integer() {
                Some(value) if (1..=MAX_HISTORY_SIZE as i64).contains(&value) => config.history_size = value as usize,
                _ => warnings.push(format!("config {source}: history_size must be from 1 to {MAX_HISTORY_SIZE}; ignored")),
            },
            "pager" => match item.as_str() {
                Some("on") => config.pager = PagerMode::On,
                Some("off") => config.pager = PagerMode::Off,
                Some("always") => config.pager = PagerMode::Always,
                _ => warnings.push(format!("config {source}: pager must be \"on\", \"off\" or \"always\"; ignored")),
            },
            "null" => match item.as_str() {
                Some(value) => config.null = value.to_string(),
                None => warnings.push(format!("config {source}: null must be a string; ignored")),
            },
            other => warnings.push(format!("config {source}: unknown setting \"{other}\"; ignored")),
        }
    }
    (config, warnings)
}

/// Where the configuration file is, or `None` when it is turned off.
pub fn config_path() -> Option<PathBuf> {
    match std::env::var_os("PGARBOR_CONFIG") {
        Some(path) => (!path.is_empty()).then(|| PathBuf::from(path)),
        None => default_config_path(),
    }
}

/// Where saved queries are kept: `$PGARBOR_QUERIES`, else `queries.json` beside the configuration
/// file (beside its default place when the file is turned off). `None` without a home directory.
pub fn queries_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PGARBOR_QUERIES").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    config_path().or_else(default_config_path).map(|config| config.with_file_name("queries.json"))
}

fn default_config_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => home_dir()?.join(".config"),
    };
    Some(base.join("pgarbor").join("config.toml"))
}

/// Where the startup file is, or `None` when it is turned off.
pub fn rc_path() -> Option<PathBuf> {
    match std::env::var_os("PGARBORRC") {
        Some(path) => (!path.is_empty()).then(|| PathBuf::from(path)),
        None => home_dir().map(|home| home.join(".pgarborrc")),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// Read the configuration file. A missing file is normal and silent; any other problem is a
/// warning and the defaults.
pub fn load() -> (Config, Vec<String>) {
    let Some(path) = config_path() else { return (Config::default(), Vec::new()) };
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text, &path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), Vec::new()),
        Err(e) => (Config::default(), vec![format!("could not read config file {}: {e}; using the defaults", path.display())]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        assert_eq!(parse("", "c.toml"), (Config::default(), Vec::new()));
    }

    #[test]
    fn reads_every_known_key() {
        let text = "timing = true\nexpanded = true\ntheme = \"light\"\nhistory_size = 50\n";
        let (config, warnings) = parse(text, "c.toml");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(config, Config { timing: true, expanded: true, theme: Theme::Light, history_size: 50, ..Config::default() });
    }

    #[test]
    fn reads_pager_and_null() {
        let (config, warnings) = parse("pager = \"off\"\nnull = \"(null)\"\n", "c.toml");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!((config.pager, config.null.as_str()), (PagerMode::Off, "(null)"));
    }

    #[test]
    fn bad_values_warn_and_keep_the_default() {
        let text = "timing = \"yes\"\ntheme = \"neon\"\nhistory_size = 0\nflavor = 1\n";
        let (config, warnings) = parse(text, "c.toml");
        assert_eq!(config, Config::default());
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("unknown setting \"flavor\"")));
    }

    #[test]
    fn broken_toml_warns_and_uses_defaults() {
        let (config, warnings) = parse("timing = [", "bad.toml");
        assert_eq!(config, Config::default());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("could not read config file bad.toml"), "{warnings:?}");
    }

    #[test]
    fn history_size_has_an_upper_bound() {
        let (config, warnings) = parse(&format!("history_size = {}", MAX_HISTORY_SIZE + 1), "c.toml");
        assert_eq!(config.history_size, DEFAULT_HISTORY_SIZE);
        assert_eq!(warnings.len(), 1);
    }
}
