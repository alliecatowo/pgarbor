//! Extras of the shell (issue 146). `\e` and `\ef` edit a query or a function in `$EDITOR` and run
//! the result; `\save`, `\run` and `\saved` keep named queries beside the configuration file; `\watch`
//! runs the last query again until Ctrl-C; `\export` writes the last result to a `.csv` or `.json`
//! file (the output format itself is `\pset format`, in `shell_display`). None of them changes what the server
//! answers. They only decide what the shell does with the answer, and they run only when asked.
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pgarbor::{Session, StatementOutput, StatementResult};

use crate::cmd::shell::process_items;
use crate::cmd::shell_meta::{MetaOutcome, ShellSettings};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::render;
use crate::signals;
use crate::sql_script::split_script;
use crate::table::{self, Table};

/// Seconds between runs of `\watch` when no interval is given (psql's default).
const DEFAULT_WATCH_SECONDS: f64 = 2.0;
/// Longest accepted watch interval: one day.
const MAX_WATCH_SECONDS: f64 = 86_400.0;
/// Characters of a saved query shown in `\saved`.
const LIST_WIDTH: usize = 60;

/// Remember what the last statement list did: its text for `\e`, `\save` and `\watch`, and its
/// last result for `\export`. Called for every statement the shell runs, after its output is
/// printed; the result is moved, not copied, so a large result costs nothing extra.
pub fn remember(settings: &mut ShellSettings, sql: &str, mut statements: Vec<StatementOutput>) {
    settings.last_sql = Some(sql.to_owned());
    settings.last_result = statements.pop().map(|statement| statement.result);
}

/// Run one extra. `command` is the name without the backslash. Errors are shown on the
/// diagnostic stream and the shell goes on, as psql does; only `Quit` ends the session.
pub fn run(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, command: &str, arg: &str) -> CliResult<MetaOutcome> {
    let outcome = match command {
        "e" => edit(ctx, session, settings, branch, arg, EditTarget::Query),
        "ef" => edit(ctx, session, settings, branch, arg, EditTarget::Function),
        "save" => save(ctx, settings, arg),
        "run" => run_saved(ctx, session, settings, branch, arg),
        "saved" => list_saved(ctx),
        "watch" => watch(ctx, session, settings, branch, arg),
        "export" => export(ctx, session, settings, arg),
        other => Err(CliError::internal(format!("\\{other} is not a shell extra"))),
    };
    match outcome {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            error.render(ctx);
            ctx.failed = true;
            Ok(MetaOutcome::Continue)
        }
    }
}

fn execute_text(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, sql: &str) -> CliResult<MetaOutcome> {
    let items = split_script(sql)?;
    Ok(if process_items(ctx, session, settings, branch, items)? { MetaOutcome::Quit } else { MetaOutcome::Continue })
}

// ---- editor -----------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditTarget {
    /// `\e`: the last query, or the file named after it (edited in place, not removed).
    Query,
    /// `\ef`: the definition of a function, as `pg_get_functiondef` prints it.
    Function,
}

fn edit(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, arg: &str, target: EditTarget) -> CliResult<MetaOutcome> {
    let command = if target == EditTarget::Query { "\\e" } else { "\\ef" };
    if !std::io::stdin().is_terminal() {
        return Err(CliError::usage(format!("{command} needs an interactive terminal")));
    }
    let arg = arg.trim();
    let (text, file) = match target {
        EditTarget::Function => match function_definition(ctx, session, arg)? {
            Some(text) => (text, None),
            None => return Ok(MetaOutcome::Continue),
        },
        EditTarget::Query if !arg.is_empty() => {
            let path = PathBuf::from(arg);
            (read_or_empty(&path)?, Some(path))
        }
        EditTarget::Query => (settings.last_sql.clone().unwrap_or_default(), None),
    };
    let edited = match file {
        Some(path) => edit_file(&path)?,
        None => edit_file(&temp_file(&text)?.0)?,
    };
    // As in psql, what the editor did not save is not run.
    let Some(edited) = edited else {
        if target == EditTarget::Function {
            ctx.out_line("No changes");
        }
        return Ok(MetaOutcome::Continue);
    };
    // An empty buffer runs nothing, as in psql.
    if edited.trim().is_empty() {
        return Ok(MetaOutcome::Continue);
    }
    execute_text(ctx, session, settings, branch, &edited)
}

/// The definition of `name` (empty name: an empty buffer). `None` after the server's error was shown.
fn function_definition(ctx: &mut Ctx, session: &mut Session, name: &str) -> CliResult<Option<String>> {
    if name.is_empty() {
        return Ok(Some(String::new()));
    }
    let sql = crate::cmd::shell_describe::function_definition_sql(name);
    let output = session.simple_query_raw(&sql);
    if let Some(error) = &output.error {
        render::print_error(ctx, &sql, error)?;
        return Ok(None);
    }
    for statement in &output.statements {
        if let StatementResult::Rows { columns, rows, .. } = &statement.result {
            let table = render::rows_to_table(session, columns, rows)?;
            if let Some(Some(text)) = table.rows.first().and_then(|row| row.first()) {
                return Ok(Some(text.clone()));
            }
        }
    }
    Err(CliError::not_found(format!("function \"{name}\" does not exist")))
}

/// Delete the buffer file when it goes out of scope, also when editing failed.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file(text: &str) -> CliResult<TempFile> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = std::env::temp_dir().join(format!("pgarbor-edit-{}-{nanos}.sql", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|e| CliError::io("could not create the edit buffer", &e))?;
    let buffer = TempFile(path);
    file.write_all(text.as_bytes()).map_err(|e| CliError::io("could not write the edit buffer", &e))?;
    // A save shortly after must change the time, also where the file system keeps whole seconds.
    let earlier = SystemTime::now() - Duration::from_secs(5);
    file.set_modified(earlier).map_err(|e| CliError::io("could not date the edit buffer", &e))?;
    Ok(buffer)
}

/// Run the editor on `path` and return its text if the editor saved it: the size or the time changed.
fn edit_file(path: &Path) -> CliResult<Option<String>> {
    let stamp = || std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()));
    let before = stamp();
    run_editor(path)?;
    let after = std::fs::metadata(path).map_err(|e| CliError::io(&format!("could not read \"{}\"", path.display()), &e))?;
    if before == Some((after.len(), after.modified().ok())) {
        return Ok(None);
    }
    read_or_empty(path).map(Some)
}

fn read_or_empty(path: &Path) -> CliResult<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(CliError::io(&format!("could not read \"{}\"", path.display()), &e)),
    }
}

/// `$EDITOR`, else `$VISUAL`, else `vi`. Blank values count as unset.
pub fn choose_editor(editor: Option<&str>, visual: Option<&str>) -> String {
    [editor, visual].into_iter().flatten().map(str::trim).find(|value| !value.is_empty()).unwrap_or("vi").to_owned()
}

fn run_editor(path: &Path) -> CliResult<()> {
    let editor = choose_editor(std::env::var("EDITOR").ok().as_deref(), std::env::var("VISUAL").ok().as_deref());
    // The editor string may carry arguments, so it goes through the shell; the path is passed as "$@".
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$@\""))
        .arg("pgarbor-editor")
        .arg(path)
        .status()
        .map_err(|e| CliError::io(&format!("could not start the editor \"{editor}\""), &e))?;
    if status.success() {
        Ok(())
    } else {
        Err(CliError::failure(format!("the editor \"{editor}\" exited with {status}")))
    }
}

// ---- saved queries ----------------------------------------------------------------------------

fn store_path() -> CliResult<PathBuf> {
    crate::config::queries_path().ok_or_else(|| CliError::usage("no home directory: set PGARBOR_QUERIES to the file for saved queries"))
}

/// The saved-queries file: one JSON object from name to SQL text. Empty text is an empty store.
pub fn parse_store(text: &str) -> Result<BTreeMap<String, String>, String> {
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(text).map_err(|e| e.to_string())
}

pub fn render_store(queries: &BTreeMap<String, String>) -> Result<String, String> {
    let mut text = serde_json::to_string_pretty(queries).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

/// Names hold letters, digits, `_`, `-` and `.`, so they can be typed and never need quoting.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn load_store() -> CliResult<(PathBuf, BTreeMap<String, String>)> {
    let path = store_path()?;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let queries = parse_store(&text).map_err(|e| CliError::data(format!("saved queries file \"{}\" is not valid: {e}", path.display())))?;
            Ok((path, queries))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((path, BTreeMap::new())),
        Err(e) => Err(CliError::io(&format!("could not read \"{}\"", path.display()), &e)),
    }
}

/// Hold the store for one read, change and replace, so that no shell writes over what another just saved. The lock is
/// on a file of its own, as the store is replaced, and ends when the returned file is dropped.
fn lock_store(path: &Path) -> CliResult<std::fs::File> {
    if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(folder).map_err(|e| CliError::io(&format!("could not create \"{}\"", folder.display()), &e))?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let name = PathBuf::from(name);
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&name)
        .and_then(|file| file.lock().map(|()| file));
    lock.map_err(|e| CliError::io(&format!("could not lock \"{}\"", name.display()), &e))
}

/// Write to a sibling temporary file and rename it over the store, so a failed write keeps the old file.
fn write_store(path: &Path, queries: &BTreeMap<String, String>) -> CliResult<()> {
    let text = render_store(queries).map_err(|e| CliError::internal(format!("saved queries serialization failed: {e}")))?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(".{}-{nanos}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    create_file(&tmp, text.as_bytes()).map_err(|e| CliError::io(&format!("could not write \"{}\"", tmp.display()), &e))?;
    std::fs::rename(&tmp, path).map_err(|e| CliError::io(&format!("could not replace \"{}\"", path.display()), &e))
}

fn save(ctx: &mut Ctx, settings: &ShellSettings, arg: &str) -> CliResult<MetaOutcome> {
    let (name, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
    if !valid_name(name) {
        return Err(CliError::usage("usage: \\save NAME [SQL]; NAME has letters, digits, '_', '-' or '.'"));
    }
    let rest = rest.trim();
    let sql = if rest.is_empty() {
        settings.last_sql.clone().ok_or_else(|| CliError::usage("no query to save: run a statement first or give the SQL after the name"))?
    } else {
        rest.to_owned()
    };
    let _lock = lock_store(&store_path()?)?;
    let (path, mut queries) = load_store()?;
    let replaced = queries.insert(name.to_owned(), sql).is_some();
    write_store(&path, &queries)?;
    ctx.out_line(&format!("{} query \"{name}\".", if replaced { "Replaced saved" } else { "Saved" }));
    Ok(MetaOutcome::Continue)
}

fn run_saved(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, arg: &str) -> CliResult<MetaOutcome> {
    let name = arg.trim();
    if name.is_empty() {
        return Err(CliError::usage("usage: \\run NAME"));
    }
    let (_, queries) = load_store()?;
    let sql = queries.get(name).cloned().ok_or_else(|| CliError::not_found(format!("no saved query named \"{name}\"")))?;
    // Running it again from inside itself would recurse until the stack overflows.
    if settings.running_saved.iter().any(|running| running == name) {
        return Err(CliError::usage(format!("saved query \"{name}\" is already running; \\run does not re-enter it")));
    }
    settings.running_saved.push(name.to_owned());
    let outcome = execute_text(ctx, session, settings, branch, &sql);
    settings.running_saved.pop();
    outcome
}

/// The first `LIST_WIDTH` characters of the query on one line.
pub fn summary(sql: &str) -> String {
    let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > LIST_WIDTH {
        let cut: String = flat.chars().take(LIST_WIDTH - 3).collect();
        format!("{cut}...")
    } else {
        flat
    }
}

fn list_saved(ctx: &mut Ctx) -> CliResult<MetaOutcome> {
    let (_, queries) = load_store()?;
    if queries.is_empty() {
        ctx.out_line("No saved queries.");
        return Ok(MetaOutcome::Continue);
    }
    let table = Table {
        headers: vec!["Name".to_owned(), "Query".to_owned()],
        rows: queries.iter().map(|(name, sql)| vec![Some(name.clone()), Some(summary(sql))]).collect(),
        right_align: vec![false, false],
    };
    for line in table::render_aligned(&table, true)?.split_terminator('\n') {
        ctx.out_line(line);
    }
    Ok(MetaOutcome::Continue)
}

// ---- watch ------------------------------------------------------------------------------------

/// A watch interval in seconds: more than zero and at most one day.
pub fn watch_interval(seconds: f64) -> Result<Duration, String> {
    if seconds.is_finite() && seconds > 0.0 && seconds <= MAX_WATCH_SECONDS {
        Ok(Duration::from_secs_f64(seconds))
    } else {
        Err(format!("watch interval must be more than 0 and at most {MAX_WATCH_SECONDS} seconds"))
    }
}

/// Run `run_once` now and again every `interval` until Ctrl-C. `run_once` returns `Ok(true)` to end
/// the loop at once (the shell's quit); the result says whether that happened. A failed run is
/// shown by `run_once` itself and does not stop the loop.
pub fn watch_loop(ctx: &mut Ctx, interval: Duration, mut run_once: impl FnMut(&mut Ctx) -> CliResult<bool>) -> CliResult<bool> {
    // Only Ctrl-C ends the watch; SIGTERM and SIGHUP keep their normal effect on the process.
    let _guard = signals::guard_interrupt().map_err(|e| CliError::io("could not install signal handlers", &e))?;
    loop {
        // psql's title: the time in the C locale's `%c`, then the interval (`(every 2s)`).
        ctx.out_line(&format!("{} (every {}s)", now_text(), interval.as_secs_f64()));
        ctx.out_line("");
        if run_once(ctx)? {
            return Ok(true);
        }
        if !signals::pause(interval) {
            return Ok(false);
        }
    }
}

/// The current local time as psql's `%c` prints it.
fn now_text() -> String {
    let mut buf = [0u8; 128];
    // SAFETY: `time` and `localtime_r` write only to the values passed; `strftime` writes at most `buf.len()` bytes.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut local: libc::tm = std::mem::zeroed();
        libc::localtime_r(&raw const now, &raw mut local);
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), c"%c".as_ptr(), &raw const local);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

fn watch(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, arg: &str) -> CliResult<MetaOutcome> {
    let sql = settings.last_sql.clone().ok_or_else(|| CliError::usage("no query to watch: run a statement first"))?;
    watch_sql(ctx, session, settings, branch, &sql, arg)
}

/// `\watch [SECONDS]` after a statement: runs `sql` again every SECONDS until Ctrl-C, as psql does.
pub fn watch_sql(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, sql: &str, arg: &str) -> CliResult<MetaOutcome> {
    let arg = arg.trim();
    let seconds = if arg.is_empty() {
        DEFAULT_WATCH_SECONDS
    } else {
        arg.parse::<f64>().map_err(|_| CliError::usage(format!("\\watch: \"{arg}\" is not a number of seconds")))?
    };
    let interval = watch_interval(seconds).map_err(CliError::usage)?;
    if sql.trim().is_empty() {
        return Err(CliError::usage("\\watch cannot be used with an empty query"));
    }
    // As in psql, a run whose query fails ends the watch; the shell goes on.
    let mut quit = false;
    watch_loop(ctx, interval, |ctx| {
        // The failure of this run alone ends the watch; the flag keeps any failure from before it.
        let before = std::mem::replace(&mut ctx.failed, false);
        quit = process_items(ctx, session, settings, branch, split_script(sql)?)?;
        let failed = ctx.failed;
        ctx.failed = before || failed;
        Ok(quit || failed)
    })?;
    Ok(if quit { MetaOutcome::Quit } else { MetaOutcome::Continue })
}

// ---- export -----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
}

/// The format a file name asks for, by its extension (case does not matter).
pub fn export_format(path: &str) -> Result<ExportFormat, String> {
    match Path::new(path).extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("csv") => Ok(ExportFormat::Csv),
        Some(ext) if ext.eq_ignore_ascii_case("json") => Ok(ExportFormat::Json),
        _ => Err(format!("\\export needs a file name ending in .csv or .json: \"{path}\"")),
    }
}

fn export(ctx: &mut Ctx, session: &mut Session, settings: &ShellSettings, arg: &str) -> CliResult<MetaOutcome> {
    let path = arg.trim();
    if path.is_empty() {
        return Err(CliError::usage("usage: \\export FILE.csv or \\export FILE.json"));
    }
    let format = export_format(path).map_err(CliError::usage)?;
    let (columns, rows) = match &settings.last_result {
        Some(StatementResult::Rows { columns, rows, .. }) => (columns, rows),
        _ => return Err(CliError::usage("nothing to export: the last statement returned no rows")),
    };
    let text = match format {
        ExportFormat::Csv => table::render_csv(&render::rows_to_table(session, columns, rows)?)?,
        ExportFormat::Json => {
            let objects = render::rows_to_json(session, columns, rows)?;
            let mut text = serde_json::to_string(&objects).map_err(|e| CliError::internal(format!("json serialization failed: {e}")))?;
            text.push('\n');
            text
        }
    };
    let written = if confirm_overwrite(ctx, path)? {
        std::fs::write(path, text)
    } else {
        create_file(Path::new(path), text.as_bytes())
    };
    written.map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => CliError::refused(format!("\"{path}\" already exists: not overwritten")),
        _ => CliError::io(&format!("could not write \"{path}\""), &e),
    })?;
    ctx.out_line(&format!("Exported {} row{} to {path}.", rows.len(), if rows.len() == 1 { "" } else { "s" }));
    Ok(MetaOutcome::Continue)
}

/// Write a file that must not exist yet.
fn create_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::OpenOptions::new().write(true).create_new(true).open(path)?.write_all(data)
}

/// An existing file is replaced only after the user types `yes`. Without a terminal, never. Returns whether there is
/// one to replace.
fn confirm_overwrite(ctx: &mut Ctx, path: &str) -> CliResult<bool> {
    if !Path::new(path).exists() {
        return Ok(false);
    }
    if !std::io::stdin().is_terminal() {
        return Err(CliError::refused(format!("\"{path}\" already exists: not overwritten")).with_hint("choose another file name"));
    }
    let _ = write!(ctx.err, "\"{path}\" exists. Type 'yes' to overwrite: ");
    let _ = ctx.err.flush();
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line);
    match read {
        Ok(_) if line.trim() == "yes" => Ok(true),
        _ => Err(CliError::refused(format!("\"{path}\" not overwritten"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_format_follows_extension() {
        assert_eq!(export_format("out.csv"), Ok(ExportFormat::Csv));
        assert_eq!(export_format("OUT.JSON"), Ok(ExportFormat::Json));
        assert!(export_format("out.txt").is_err());
        assert!(export_format("csv").is_err());
    }

    #[test]
    fn editor_prefers_editor_then_visual_then_vi() {
        assert_eq!(choose_editor(Some("nano"), Some("vim")), "nano");
        assert_eq!(choose_editor(Some("  "), Some("vim")), "vim");
        assert_eq!(choose_editor(None, Some("")), "vi");
        assert_eq!(choose_editor(None, None), "vi");
    }

    #[test]
    fn watch_interval_is_positive_and_bounded() {
        assert_eq!(watch_interval(2.0), Ok(Duration::from_secs(2)));
        assert_eq!(watch_interval(0.5), Ok(Duration::from_millis(500)));
        assert!(watch_interval(0.0).is_err());
        assert!(watch_interval(-1.0).is_err());
        assert!(watch_interval(f64::NAN).is_err());
        assert!(watch_interval(f64::INFINITY).is_err());
        assert!(watch_interval(MAX_WATCH_SECONDS + 1.0).is_err());
    }

    #[test]
    fn store_round_trips_and_rejects_garbage() {
        let mut queries = BTreeMap::new();
        queries.insert("top".to_owned(), "select 1;\nselect 2".to_owned());
        let text = render_store(&queries).expect("renders");
        assert_eq!(parse_store(&text), Ok(queries));
        assert_eq!(parse_store("  \n"), Ok(BTreeMap::new()));
        assert!(parse_store("[1, 2]").is_err());
    }

    #[test]
    fn names_are_plain_words() {
        assert!(valid_name("monthly_totals-2.v1"));
        assert!(!valid_name(""));
        assert!(!valid_name("two words"));
        assert!(!valid_name("a'b"));
    }

    #[test]
    fn summary_flattens_and_cuts() {
        assert_eq!(summary("select 1\n   from t"), "select 1 from t");
        let long = "x".repeat(100);
        let cut = summary(&long);
        assert_eq!(cut.chars().count(), LIST_WIDTH);
        assert!(cut.ends_with("..."));
    }
}
