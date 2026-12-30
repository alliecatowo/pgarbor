//! `--setup <CLIENT>` config generation split from `mcp.rs`.
use super::*;
use super::mcp_branch::EPHEMERAL_BRANCH_SEQ;

// ---------------------------------------------------------------------------
// `--setup <CLIENT>` config generation & `--write`
// ---------------------------------------------------------------------------

struct SetupTarget {
    client: &'static str,
    path: PathBuf,
    format: &'static str,
    content: String,
}

fn resolve_home_dir() -> CliResult<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| CliError::usage("could not determine home directory (HOME/USERPROFILE is unset)"))
}

fn resolve_abs_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn build_setup_command_args(args: &McpArgs) -> (String, Vec<String>) {
    let bin = std::env::current_exe()
        .ok()
        .map(|p| fs::canonicalize(&p).unwrap_or(p))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "pgarbor".to_string());
    let db_path = resolve_abs_path(&args.file);
    let mut mcp_args = vec!["mcp".to_string(), db_path.display().to_string()];
    if let Some(branch) = args.branch.as_deref() {
        mcp_args.push("--branch".to_string());
        mcp_args.push(branch.to_string());
    }
    if args.read_only {
        mcp_args.push("--read-only".to_string());
    }
    for branch in &args.protect {
        mcp_args.push("--protect".to_string());
        mcp_args.push(branch.clone());
    }
    if args.allow_protected_writes {
        mcp_args.push("--allow-protected-writes".to_string());
    }
    if let Some(audit) = args.audit_log.as_deref() {
        mcp_args.push("--audit-log".to_string());
        mcp_args.push(resolve_abs_path(audit).display().to_string());
    }
    (bin, mcp_args)
}

fn build_setup_target(client: &'static str, bin: &str, mcp_args: &[String]) -> CliResult<SetupTarget> {
    let cwd = std::env::current_dir()
        .map_err(|e| CliError::io("could not determine current directory", &e))?;
    match client {
        "claude" => {
            let content = format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "pgarbor": {
                            "command": bin,
                            "args": mcp_args
                        }
                    }
                }))
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?
            );
            Ok(SetupTarget {
                client,
                path: cwd.join(".mcp.json"),
                format: "json",
                content,
            })
        }
        "cursor" => {
            let home = resolve_home_dir()?;
            let content = format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "pgarbor": {
                            "command": bin,
                            "args": mcp_args
                        }
                    }
                }))
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?
            );
            Ok(SetupTarget {
                client,
                path: home.join(".cursor").join("mcp.json"),
                format: "json",
                content,
            })
        }
        "windsurf" => {
            let home = resolve_home_dir()?;
            let content = format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "pgarbor": {
                            "command": bin,
                            "args": mcp_args
                        }
                    }
                }))
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?
            );
            Ok(SetupTarget {
                client,
                path: home.join(".codeium").join("windsurf").join("mcp_config.json"),
                format: "json",
                content,
            })
        }
        "vscode" => {
            let content = format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "servers": {
                        "pgarbor": {
                            "type": "stdio",
                            "command": bin,
                            "args": mcp_args
                        }
                    }
                }))
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?
            );
            Ok(SetupTarget {
                client,
                path: cwd.join(".vscode").join("mcp.json"),
                format: "json",
                content,
            })
        }
        "codex" => {
            let home = resolve_home_dir()?;
            let content = render_codex_mcp_section(bin, mcp_args);
            Ok(SetupTarget {
                client,
                path: home.join(".codex").join("config.toml"),
                format: "toml",
                content,
            })
        }
        other => Err(CliError::usage(format!("unsupported MCP client \"{other}\""))),
    }
}

fn toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn render_codex_mcp_section(bin: &str, mcp_args: &[String]) -> String {
    let args_toml: Vec<String> = mcp_args.iter().map(|s| toml_basic_string(s)).collect();
    format!(
        "[mcp_servers.pgarbor]\ncommand = {}\nargs = [{}]\n",
        toml_basic_string(bin),
        args_toml.join(", ")
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TomlMlState {
    None,
    Basic,
    Literal,
}

/// Advance TOML multi-line string state across one line (outside comments and single-line strings).
fn advance_toml_ml_state(mut state: TomlMlState, line: &str) -> TomlMlState {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match state {
            TomlMlState::None => match bytes[i] {
                b'#' => return TomlMlState::None,
                b'"' if bytes.get(i + 1) == Some(&b'"') && bytes.get(i + 2) == Some(&b'"') => {
                    state = TomlMlState::Basic;
                    i += 3;
                }
                b'"' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i = (i + 2).min(bytes.len());
                        } else if bytes[i] == b'"' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
                b'\'' if bytes.get(i + 1) == Some(&b'\'') && bytes.get(i + 2) == Some(&b'\'') => {
                    state = TomlMlState::Literal;
                    i += 3;
                }
                b'\'' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\'' {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => i += 1,
            },
            TomlMlState::Basic => {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'"'
                    && bytes.get(i + 1) == Some(&b'"')
                    && bytes.get(i + 2) == Some(&b'"')
                {
                    let mut run = 3;
                    while i + run < bytes.len() && bytes[i + run] == b'"' {
                        run += 1;
                    }
                    // TOML allows 0..=2 extra quote chars immediately before the closing `"""`.
                    i += run;
                    state = TomlMlState::None;
                } else {
                    i += 1;
                }
            }
            TomlMlState::Literal => {
                if bytes[i] == b'\''
                    && bytes.get(i + 1) == Some(&b'\'')
                    && bytes.get(i + 2) == Some(&b'\'')
                {
                    let mut run = 3;
                    while i + run < bytes.len() && bytes[i + run] == b'\'' {
                        run += 1;
                    }
                    i += run;
                    state = TomlMlState::None;
                } else {
                    i += 1;
                }
            }
        }
    }
    state
}

/// Parse a TOML table header (`[a.b]` or `[[a.b]]`, allowing trailing `# comment`) into key parts.
fn parse_toml_header_path(line: &str) -> Option<Vec<String>> {
    let s = line.trim_start();
    let (double, mut rest) = if let Some(r) = s.strip_prefix("[[") {
        (true, r)
    } else {
        (false, s.strip_prefix('[')?)
    };
    let mut keys = Vec::new();
    loop {
        rest = rest.trim_start();
        let key = if let Some(after) = rest.strip_prefix('"') {
            let mut val = String::new();
            let mut chars = after.char_indices();
            let mut end = None;
            while let Some((idx, ch)) = chars.next() {
                if ch == '\\' {
                    let (_, esc) = chars.next()?;
                    val.push(match esc {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        '\\' => '\\',
                        '"' => '"',
                        other => other,
                    });
                } else if ch == '"' {
                    end = Some(idx + 1);
                    break;
                } else {
                    val.push(ch);
                }
            }
            rest = &after[end?..];
            val
        } else if let Some(after) = rest.strip_prefix('\'') {
            let close = after.find('\'')?;
            let val = after[..close].to_string();
            rest = &after[close + 1..];
            val
        } else {
            let len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if len == 0 {
                return None;
            }
            let val = rest[..len].to_string();
            rest = &rest[len..];
            val
        };
        keys.push(key);
        rest = rest.trim_start();
        if let Some(after_dot) = rest.strip_prefix('.') {
            rest = after_dot;
            continue;
        }
        let after_close = if double {
            rest.strip_prefix("]]")?
        } else {
            rest.strip_prefix(']')?
        };
        let tail = after_close.trim_start();
        if tail.is_empty() || tail.starts_with('#') {
            return Some(keys);
        }
        return None;
    }
}

fn is_pgarbor_mcp_section(path: &[String]) -> bool {
    path.len() >= 2 && path[0] == "mcp_servers" && path[1] == "pgarbor"
}

pub(super) fn merge_codex_toml(existing: &str, bin: &str, mcp_args: &[String], path: &Path) -> CliResult<String> {
    if !existing.trim().is_empty() {
        existing.parse::<toml_edit::DocumentMut>().map_err(|e| {
            CliError::usage(format!("existing TOML in \"{}\" is invalid: {e}", path.display()))
        })?;
    }
    let section = render_codex_mcp_section(bin, mcp_args);
    let mut kept = Vec::new();
    let mut skipping = false;
    let mut ml_state = TomlMlState::None;
    for line in existing.lines() {
        if ml_state == TomlMlState::None
            && let Some(header_path) = parse_toml_header_path(line)
        {
            skipping = is_pgarbor_mcp_section(&header_path);
            if !skipping {
                kept.push(line);
            }
            ml_state = advance_toml_ml_state(ml_state, line);
            continue;
        }
        ml_state = advance_toml_ml_state(ml_state, line);
        if !skipping {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    let merged = if kept.is_empty() {
        section
    } else {
        format!("{}\n\n{section}", kept.join("\n"))
    };
    merged.parse::<toml_edit::DocumentMut>().map_err(|e| {
        CliError::usage(format!(
            "could not safely merge [mcp_servers.pgarbor] into \"{}\": {e}",
            path.display()
        ))
    })?;
    Ok(merged)
}

fn atomic_write_file(path: &Path, content: &str) -> CliResult<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let seq = EPHEMERAL_BRANCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("config");
    let tmp = dir.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&tmp)
        .map_err(|e| CliError::io(&format!("could not create temp file \"{}\"", tmp.display()), &e))?;
    let write_res = f.write_all(content.as_bytes()).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(CliError::io(&format!("could not write temp file \"{}\"", tmp.display()), &e));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        CliError::io(&format!("could not replace \"{}\"", path.display()), &e)
    })
}

fn write_setup_target(target: &SetupTarget, bin: &str, mcp_args: &[String]) -> CliResult<()> {
    if let Some(parent) = target.path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| {
            CliError::io(&format!("could not create directory \"{}\"", parent.display()), &e)
        })?;
    }
    if target.format == "toml" {
        let existing = if target.path.exists() {
            fs::read_to_string(&target.path).map_err(|e| {
                CliError::io(&format!("could not read \"{}\"", target.path.display()), &e)
            })?
        } else {
            String::new()
        };
        let out = merge_codex_toml(&existing, bin, mcp_args, &target.path)?;
        return atomic_write_file(&target.path, &out);
    }

    let root_key = if target.client == "vscode" { "servers" } else { "mcpServers" };
    let mut root: Value = if target.path.exists() {
        let raw = fs::read_to_string(&target.path).map_err(|e| {
            CliError::io(&format!("could not read \"{}\"", target.path.display()), &e)
        })?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).map_err(|e| {
                CliError::usage(format!("existing JSON in \"{}\" is invalid: {e}", target.path.display()))
            })?
        }
    } else {
        json!({})
    };
    let Some(root_obj) = root.as_object_mut() else {
        return Err(CliError::usage(format!(
            "existing JSON root in \"{}\" must be an object",
            target.path.display()
        )));
    };
    let servers_entry = root_obj.entry(root_key.to_string()).or_insert_with(|| json!({}));
    let Some(servers_obj) = servers_entry.as_object_mut() else {
        return Err(CliError::usage(format!(
            "\"{root_key}\" in \"{}\" must be an object",
            target.path.display()
        )));
    };
    let entry = if target.client == "vscode" {
        json!({ "type": "stdio", "command": bin, "args": mcp_args })
    } else {
        json!({ "command": bin, "args": mcp_args })
    };
    servers_obj.insert("pgarbor".to_string(), entry);
    let mut out = serde_json::to_string_pretty(&root)
        .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?;
    out.push('\n');
    atomic_write_file(&target.path, &out)
}

pub(super) fn run_setup(ctx: &mut Ctx, args: &McpArgs, client: &str) -> CliResult<Exit> {
    let clients: &[&'static str] = match client {
        "claude" => &["claude"],
        "cursor" => &["cursor"],
        "codex" => &["codex"],
        "windsurf" => &["windsurf"],
        "vscode" => &["vscode"],
        "all" => &["claude", "cursor", "codex", "windsurf", "vscode"],
        other => return Err(CliError::usage(format!("unsupported MCP client \"{other}\""))),
    };
    let (bin, mcp_args) = build_setup_command_args(args);
    let mut targets = Vec::with_capacity(clients.len());
    for c in clients {
        targets.push(build_setup_target(c, &bin, &mcp_args)?);
    }

    if args.write {
        let mut written = Vec::with_capacity(targets.len());
        for t in &targets {
            write_setup_target(t, &bin, &mcp_args)?;
            written.push(json!({
                "client": t.client,
                "path": t.path.display().to_string(),
                "format": t.format
            }));
        }
        if ctx.json {
            ctx.emit_json(&json!({ "written": written }))?;
        } else {
            for t in &targets {
                ctx.out_line(&format!("wrote {} MCP config to {}", t.client, t.path.display()));
            }
        }
        return Ok(Exit::OK);
    }

    if ctx.json {
        if targets.len() == 1 {
            let t = &targets[0];
            ctx.emit_json(&json!({
                "client": t.client,
                "path": t.path.display().to_string(),
                "format": t.format,
                "content": t.content
            }))?;
        } else {
            let map: Map<String, Value> = targets
                .iter()
                .map(|t| {
                    (
                        t.client.to_string(),
                        json!({
                            "path": t.path.display().to_string(),
                            "format": t.format,
                            "content": t.content
                        }),
                    )
                })
                .collect();
            ctx.emit_json(&Value::Object(map))?;
        }
        return Ok(Exit::OK);
    }

    if targets.len() == 1 {
        ctx.out_line(targets[0].content.trim_end_matches('\n'));
    } else {
        for (i, t) in targets.iter().enumerate() {
            if i > 0 {
                ctx.out_line("");
            }
            ctx.out_line(&format!("# {} ({})", t.client, t.path.display()));
            ctx.out_line(t.content.trim_end_matches('\n'));
        }
    }
    Ok(Exit::OK)
}
