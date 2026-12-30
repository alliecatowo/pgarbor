//! Text, JSON, XML, and YAML writers and runtime property helpers for EXPLAIN output.
use super::{
    int_prop, vnum, vstr, ActualStats, ExplainSession, NodeActual, SortMethod, SortReport, TNode,
    Val,
};
use crate::plan::{Prop, PropValue};
use pgarbor_common::iocounts::IoCounts;
use pgarbor_sql::ir::{ExplainOptions, ExplainSerialize};

pub(super) fn serialize_name(format: ExplainSerialize) -> &'static str {
    match format {
        ExplainSerialize::Text => "text",
        ExplainSerialize::Binary => "binary",
    }
}

/// Entries of the single top-level object: `Plan`, `Settings`, then the footer keys (ANALYZE only).
pub(super) fn top_entries(
    root: &TNode,
    options: &ExplainOptions,
    session: &ExplainSession,
    actual: Option<&ActualStats>,
) -> Vec<(String, Val)> {
    let mut top = vec![("Plan".to_string(), node_val(root, options))];
    if options.settings {
        let entries = session.settings.iter().map(|(name, value)| (name.clone(), vstr(value))).collect();
        top.push(("Settings".to_string(), Val::Obj(entries)));
    }
    if let Some(id) = session.query_id.filter(|_| options.verbose) {
        top.push(("Query Identifier".to_string(), vnum(id as f64, 0)));
    }
    let mut planning = Vec::new();
    if options.buffers {
        planning.extend(buffer_entries(session.planning.buffers, session.io_timing));
    }
    if let Some(m) = session.planning.memory {
        planning.push(("Memory Used".to_string(), vnum(m.used.div_ceil(1024) as f64, 0)));
        planning.push(("Memory Allocated".to_string(), vnum(m.allocated.div_ceil(1024) as f64, 0)));
    }
    if !planning.is_empty() {
        top.push(("Planning".to_string(), Val::Obj(planning)));
    }
    if options.summary {
        top.push(("Planning Time".to_string(), vnum(session.planning.ms, 3)));
    }
    if let Some(a) = actual {
        let triggers: Vec<Val> = a.triggers.triggers.iter().map(|t| t.entries(options)).collect();
        top.push(("Triggers".to_string(), if triggers.is_empty() { Val::EmptyGroup } else { Val::Arr(triggers) }));
        if let (Some(format), Some(s)) = (options.serialize, a.serialization) {
            let mut entries = Vec::new();
            if options.timing {
                entries.push(("Time".to_string(), vnum(s.time_ms, 3)));
            }
            // PG rounds the volume up to whole kilobytes.
            entries.push(("Output Volume".to_string(), vnum(s.bytes.div_ceil(1024) as f64, 0)));
            entries.push(("Format".to_string(), vstr(serialize_name(format))));
            // Serializing reads no pages.
            if options.buffers {
                entries.extend(buffer_entries(IoCounts::default(), session.io_timing));
            }
            top.push(("Serialization".to_string(), Val::Obj(entries)));
        }
        // PG: `Execution Time` is printed only with SUMMARY on (`es->summary && es->analyze`).
        if options.summary {
            top.push(("Execution Time".to_string(), vnum(a.execution_ms, 3)));
        }
    }
    top
}

// ---------------------------------------------------------------------------------------------
// Text format
// ---------------------------------------------------------------------------------------------

/// Print a node: `arrow` is the column of its `->` (`None` for the root). Properties sit two columns
/// right of the label text (root: column 2; child: arrow column + 6). Each heading block (`InitPlan 2`,
/// `SubPlan 1`, `CTE x`) is printed at the owner's property column, its plan one step further right.
pub(super) fn text_node(out: &mut Vec<String>, t: &TNode, arrow: Option<usize>, opts: &ExplainOptions) {
    let (prefix, props_col) = match arrow {
        None => (String::new(), 2usize),
        Some(col) => (format!("{}->  ", " ".repeat(col)), col + 6),
    };
    let mut line = format!("{}{}", prefix, t.label);
    if opts.costs
        && let Some(e) = t.cost {
            line.push_str(&format!(
                "  (cost={:.2}..{:.2} rows={:.0} width={})",
                e.startup_cost, e.total_cost, e.rows, e.width
            ));
        }
    if let Some(a) = &t.actual {
        if a.loops == 0 {
            line.push_str(" (never executed)");
        } else if opts.timing {
            line.push_str(&format!(
                " (actual time={:.3}..{:.3} rows={:.2} loops={})",
                a.startup_ms, a.total_ms, a.rows, a.loops
            ));
        } else {
            line.push_str(&format!(" (actual rows={:.2} loops={})", a.rows, a.loops));
        }
    }
    out.push(line);
    let pad = " ".repeat(props_col);
    if t.disabled {
        out.push(format!("{pad}Disabled: true"));
    }
    // PG `ExplainNode` shows the target list before `show_modifytable_info` names the result relations.
    let output = t.props.iter().take_while(|p| p.key == "Output").count();
    for (i, p) in t.props.iter().enumerate() {
        if i == output {
            out.extend(t.members.iter().map(|m| format!("{pad}{m}")));
        }
        out.push(format!("{}{}: {}", pad, p.key, prop_text(&p.value)));
    }
    if output == t.props.len() {
        out.extend(t.members.iter().map(|m| format!("{pad}{m}")));
    }
    for c in &t.children {
        match &c.heading {
            Some(h) => {
                out.push(format!("{}{}", pad, h));
                text_node(out, c, Some(props_col + 2), opts);
            }
            None => text_node(out, c, Some(props_col), opts),
        }
    }
}

/// The buffer counts of a node under their names (PG `show_buffer_usage`). Pages are written when a
/// transaction commits, never dirtied by a plan node, and nothing is spilled to temporary files. Local buffers are those of temporary tables.
pub(super) fn buffer_entries(use_: IoCounts, io_timing: bool) -> Vec<(String, Val)> {
    let mut out: Vec<(String, Val)> = [
        ("Shared Hit Blocks", use_.hits),
        ("Shared Read Blocks", use_.reads),
        ("Shared Dirtied Blocks", 0),
        ("Shared Written Blocks", use_.writes),
        ("Local Hit Blocks", use_.local_hits),
        ("Local Read Blocks", use_.local_reads),
        ("Local Dirtied Blocks", 0),
        ("Local Written Blocks", 0),
        ("Temp Read Blocks", 0),
        ("Temp Written Blocks", 0),
    ]
    .into_iter()
    .map(|(key, n)| (key.to_string(), vnum(n as f64, 0)))
    .collect();
    if io_timing {
        for (of, read_ns, write_ns) in [("Shared", use_.read_ns, use_.write_ns), ("Local", 0, 0), ("Temp", 0, 0)] {
            out.push((format!("{of} I/O Read Time"), vnum(read_ns as f64 / 1e6, 3)));
            out.push((format!("{of} I/O Write Time"), vnum(write_ns as f64 / 1e6, 3)));
        }
    }
    out
}

/// The `Buffers` and `I/O Timings` lines of the text format, each only with what is not zero.
pub(super) fn buffer_lines(use_: IoCounts, io_timing: bool) -> impl Iterator<Item = (&'static str, String)> {
    let pools: [(&str, &[(&str, u64)]); 2] = [
        ("shared", &[("hit", use_.hits), ("read", use_.reads), ("written", use_.writes)]),
        ("local", &[("hit", use_.local_hits), ("read", use_.local_reads)]),
    ];
    let shown: Vec<String> = pools
        .iter()
        .filter_map(|(pool, counts)| {
            let parts: Vec<String> =
                counts.iter().filter(|(_, n)| *n > 0).map(|(name, n)| format!("{name}={n}")).collect();
            (!parts.is_empty()).then(|| format!("{pool} {}", parts.join(" ")))
        })
        .collect();
    let buffers = (!shown.is_empty()).then(|| ("Buffers", shown.join(", ")));
    let times: Vec<String> = [("read", use_.read_ns), ("write", use_.write_ns)]
        .iter()
        .filter(|(_, ns)| io_timing && *ns > 0)
        .map(|(name, ns)| format!("{name}={:.3}", *ns as f64 / 1e6))
        .collect();
    let timings = (!times.is_empty()).then(|| ("I/O Timings", format!("shared {}", times.join(" "))));
    buffers.into_iter().chain(timings)
}

/// EXPLAIN ANALYZE: a scan with a `Filter` shows `Rows Removed by Filter` right after it (PG:
/// `show_instrumentation_count`, averaged per loop). Nodes without a filter or without a count get
/// no extra line, and the text format also omits it when no row was removed. The other counters of a
/// scan ([`ScanCounters`]) follow PostgreSQL's order: the recheck count after its condition, heap blocks,
/// heap fetches and index searches last, as totals.
pub(super) fn with_removed_by_filter(props: &[Prop], actual: Option<&NodeActual>, text: bool) -> Vec<Prop> {
    let mut out = props.to_vec();
    let removed = actual.and_then(|a| a.removed_by_filter.map(|n| (n, a.loops))).filter(|(n, _)| !text || *n > 0.0);
    if let (Some((total, loops)), Some(pos)) = (removed, props.iter().position(|p| p.key == "Filter")) {
        let per_loop = if loops == 0 { 0.0 } else { total / loops as f64 };
        out.insert(
            pos + 1,
            Prop { key: "Rows Removed by Filter".to_string(), value: PropValue::Int(per_loop.round_ties_even() as i64) },
        );
    }
    let Some(actual) = actual else { return out };
    let int = int_prop;
    if let Some(m) = actual.scan.merge_tuples {
        // PG `show_modifytable_info`: the text line names only the counts that are not zero.
        let counts = [("Inserted", m.inserted), ("Updated", m.updated), ("Deleted", m.deleted), ("Skipped", m.skipped)];
        if !text {
            out.extend(counts.iter().map(|(name, n)| int(&format!("Tuples {name}"), *n)));
        } else if counts.iter().any(|(_, n)| *n > 0) {
            let shown = counts.iter().filter(|(_, n)| *n > 0).map(|(name, n)| format!("{}={n}", name.to_lowercase()));
            let value = PropValue::Text(shown.collect::<Vec<_>>().join(" "));
            out.push(Prop { key: "Tuples".to_string(), value });
        }
    }
    if let Some(total) = actual.scan.removed_by_recheck.filter(|n| !text || *n > 0)
        && let Some(pos) = props.iter().position(|p| p.key == "Recheck Cond" || p.key == "Index Cond") {
            let per_loop = (total as f64 / actual.loops.max(1) as f64).round_ties_even() as u64;
            out.insert(pos + 1, int("Rows Removed by Index Recheck", per_loop));
        }
    if let Some(total) = actual.scan.removed_by_join_filter.filter(|n| !text || *n > 0)
        && let Some(pos) = out.iter().position(|p| p.key == "Join Filter") {
            let per_loop = (total as f64 / actual.loops.max(1) as f64).round_ties_even() as u64;
            out.insert(pos + 1, int("Rows Removed by Join Filter", per_loop));
        }
    if let Some(n) = actual.scan.heap_blocks {
        if !text {
            out.push(int("Exact Heap Blocks", n));
            out.push(int("Lossy Heap Blocks", 0));
        } else if n > 0 {
            out.push(Prop { key: "Heap Blocks".to_string(), value: PropValue::Text(format!("exact={n}")) });
        }
    }
    if let Some(n) = actual.scan.heap_fetches {
        out.push(int("Heap Fetches", n));
    }
    if let Some(n) = actual.scan.index_searches {
        out.push(int("Index Searches", n));
    }
    out
}

pub(super) fn expand_sampling_prop(s: &str) -> Option<Vec<Prop>> {
    let (method, rest) = s.split_once(" (")?;
    let mut depth = 1usize;
    let mut quote: Option<char> = None;
    let mut params = Vec::new();
    let mut start = 0usize;
    let mut chars = rest.char_indices().peekable();
    let mut close_idx = None;
    while let Some((i, ch)) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                if matches!(chars.peek(), Some(&(_, next)) if next == q) {
                    chars.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close_idx = Some(i);
                    break;
                }
            }
            ',' if depth == 1 => {
                params.push(rest[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    let close = close_idx?;
    let last = rest[start..close].trim();
    if !last.is_empty() || !params.is_empty() {
        params.push(last.to_string());
    }
    let tail = rest[close + 1..].trim_start();
    let mut out = vec![
        Prop { key: "Sampling Method".to_string(), value: PropValue::Text(method.to_string()) },
        Prop { key: "Sampling Parameters".to_string(), value: PropValue::List(params) },
    ];
    if let Some(seed_rest) = tail.strip_prefix("REPEATABLE (")
        && let Some(seed) = seed_rest.strip_suffix(')')
    {
        out.push(Prop { key: "Repeatable Seed".to_string(), value: PropValue::Text(seed.to_string()) });
    }
    Some(out)
}

pub(super) fn prop_text(v: &PropValue) -> String {
    match v {
        PropValue::Text(s) => s.clone(),
        PropValue::List(items) => items.join(", "),
        PropValue::Int(i) => i.to_string(),
        PropValue::Number(n) => n.clone(),
        PropValue::Bool(b) => b.to_string(),
        PropValue::Group(props) => props.iter().map(|p| format!("{}: {}", p.key, prop_text(&p.value))).collect::<Vec<_>>().join("  "),
    }
}

pub(super) fn prop_val(v: &PropValue) -> Val {
    match v {
        PropValue::Text(s) => Val::Str(s.clone()),
        PropValue::List(items) => Val::Arr(items.iter().map(|s| Val::Str(s.clone())).collect()),
        PropValue::Int(i) => Val::Num(i.to_string()),
        PropValue::Number(n) => Val::Num(n.clone()),
        PropValue::Bool(b) => Val::Bool(*b),
        PropValue::Group(props) => Val::Obj(props.iter().map(|p| (p.key.clone(), prop_val(&p.value))).collect()),
    }
}

// ---------------------------------------------------------------------------------------------
// JSON format
// ---------------------------------------------------------------------------------------------

/// The node object: `Node Type`, `Strategy`, `Partial Mode`, `Operation`, `Parent Relationship`, `Subplan Name`,
/// `Parallel Aware`, `Async Capable`, remaining extra keys, cost keys (COSTS), actual keys (ANALYZE), `Disabled`,
/// properties, `Plans`.
pub(super) fn node_val(t: &TNode, opts: &ExplainOptions) -> Val {
    let mut o: Vec<(String, Val)> = Vec::new();
    o.push(("Node Type".to_string(), vstr(&t.node_type)));
    // PG `ExplainNode` emits `Strategy`, `Partial Mode`, and `Operation` right after `Node Type`,
    // ahead of `Parent Relationship`, `Subplan Name`, and the parallel/async flags.
    for key in ["Strategy", "Partial Mode", "Operation"] {
        for (k, v) in t.extra.iter().filter(|(k, _)| *k == key) {
            o.push(((*k).to_string(), v.clone()));
        }
    }
    if !t.rel.is_empty() {
        o.push(("Parent Relationship".to_string(), vstr(t.rel)));
    }
    if let Some(h) = &t.heading {
        o.push(("Subplan Name".to_string(), vstr(h)));
    }
    o.push(("Parallel Aware".to_string(), Val::Bool(t.aware)));
    o.push(("Async Capable".to_string(), Val::Bool(false)));
    for (k, v) in t.extra.iter().filter(|(k, _)| !matches!(*k, "Strategy" | "Partial Mode" | "Operation")) {
        o.push(((*k).to_string(), v.clone()));
    }
    if opts.costs
        && let Some(e) = t.cost {
            o.push(("Startup Cost".to_string(), vnum(e.startup_cost, 2)));
            o.push(("Total Cost".to_string(), vnum(e.total_cost, 2)));
            o.push(("Plan Rows".to_string(), vnum(e.rows, 0)));
            o.push(("Plan Width".to_string(), Val::Num(e.width.to_string())));
        }
    if let Some(a) = &t.actual {
        if opts.timing {
            o.push(("Actual Startup Time".to_string(), vnum(a.startup_ms, 3)));
            o.push(("Actual Total Time".to_string(), vnum(a.total_ms, 3)));
        }
        // PG: `Actual Rows` has two decimals when the node ran, and none for a node that never did.
        let row_digits = if a.loops == 0 { 0 } else { 2 };
        o.push(("Actual Rows".to_string(), vnum(a.rows, row_digits)));
        o.push(("Actual Loops".to_string(), Val::Num(a.loops.to_string())));
    }
    o.push(("Disabled".to_string(), Val::Bool(t.disabled)));
    for p in &t.props {
        o.push((p.key.clone(), prop_val(&p.value)));
    }
    let workers: Vec<Val> = t
        .worker_sorts
        .iter()
        .filter(|(_, r)| r.method != SortMethod::InProgress)
        .map(|&(worker, SortReport { method, space })| {
            Val::Obj(vec![
                ("Worker Number".to_string(), Val::Num(worker.to_string())),
                ("Sort Method".to_string(), vstr(method.name())),
                ("Sort Space Used".to_string(), Val::Num(space.kilobytes.to_string())),
                ("Sort Space Type".to_string(), vstr(space.name())),
            ])
        })
        .collect();
    if !workers.is_empty() {
        o.push(("Workers".to_string(), Val::Arr(workers)));
    }
    if !t.children.is_empty() {
        o.push(("Plans".to_string(), Val::Arr(t.children.iter().map(|c| node_val(c, opts)).collect())));
    }
    Val::Obj(o)
}

pub(super) fn json_quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\u{8}' => o.push_str("\\b"),
            '\u{c}' => o.push_str("\\f"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Pretty-print with 2-space indentation, `"key": value`, one array item per line, no trailing commas.
/// The XML form of one value (PG `ExplainPropertyXML` / `ExplainOpenGroup`): the tag is the key with
/// every other character replaced by `-`, list members are `Item` or the singular of the list's name.
pub(super) fn xml_element(name: &str, v: &Val, indent: usize, out: &mut Vec<String>) {
    let tag: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
    let pad = " ".repeat(indent);
    let scalar = match v {
        Val::Str(s) => s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\r', "&#x0d;"),
        Val::Num(n) => n.clone(),
        Val::Bool(b) => b.to_string(),
        Val::EmptyGroup => {
            out.push(format!("{pad}<{tag}>"));
            out.push(format!("{pad}</{tag}>"));
            return;
        }
        Val::Obj(entries) => {
            out.push(format!("{pad}<{tag}>"));
            for (key, value) in entries {
                xml_element(key, value, indent + 2, out);
            }
            out.push(format!("{pad}</{tag}>"));
            return;
        }
        Val::Arr(items) => {
            out.push(format!("{pad}<{tag}>"));
            for item in items {
                let member = match (item, name) {
                    (Val::Obj(_), "Plans") => "Plan",
                    (Val::Obj(_), "Workers") => "Worker",
                    (Val::Obj(_), "Triggers") => "Trigger",
                    (Val::Obj(_), "Grouping Sets") => "Grouping Set",
                    _ => "Item",
                };
                xml_element(member, item, indent + 2, out);
            }
            out.push(format!("{pad}</{tag}>"));
            return;
        }
    };
    out.push(format!("{pad}<{tag}>{scalar}</{tag}>"));
}

pub(super) fn json_write(v: &Val, indent: usize, out: &mut String) {
    match v {
        Val::Str(s) => out.push_str(&json_quote(s)),
        Val::Num(n) => out.push_str(n),
        Val::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Val::EmptyGroup => {
            out.push_str("[\n");
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        Val::Arr(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            // PG `ExplainPropertyList` keeps a list of strings on the key's line.
            if items.iter().all(|i| matches!(i, Val::Str(_))) {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    json_write(item, indent, out);
                }
                out.push(']');
                return;
            }
            out.push_str("[\n");
            let last = items.len() - 1;
            for (i, item) in items.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 2));
                json_write(item, indent + 2, out);
                if i != last {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        Val::Obj(entries) => {
            // PG closes a group on a line of its own even when nothing is in it.
            out.push_str("{\n");
            let last = entries.len().saturating_sub(1);
            for (i, (k, item)) in entries.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 2));
                out.push_str(&json_quote(k));
                out.push_str(": ");
                json_write(item, indent + 2, out);
                if i != last {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push('}');
        }
    }
}

// ---------------------------------------------------------------------------------------------
// YAML format
// ---------------------------------------------------------------------------------------------

/// Block-style YAML: a key whose value is a mapping or sequence ends with `: ` (trailing space, as PG
/// writes `- Plan: `); mapping keys sit two columns right of their parent key; sequence items start with
/// `- ` two columns right of their key, and the first key of a mapping item shares that line.
pub(super) fn yaml_obj(entries: &[(String, Val)], indent: usize, first: Option<&str>, out: &mut Vec<String>) {
    for (i, (k, v)) in entries.iter().enumerate() {
        let lead: String = match (i, first) {
            (0, Some(f)) => f.to_string(),
            _ => " ".repeat(indent),
        };
        match v {
            Val::Obj(o) => {
                out.push(format!("{}{}: ", lead, k));
                yaml_obj(o, indent + 2, None, out);
            }
            Val::EmptyGroup => out.push(format!("{}{}: ", lead, k)),
            Val::Arr(items) if items.is_empty() => out.push(format!("{}{}: []", lead, k)),
            Val::Arr(items) => {
                out.push(format!("{}{}: ", lead, k));
                yaml_items(items, indent + 2, out);
            }
            other => out.push(format!("{}{}: {}", lead, k, yaml_scalar(other))),
        }
    }
}

pub(super) fn yaml_items(items: &[Val], col: usize, out: &mut Vec<String>) {
    for item in items {
        match item {
            Val::Obj(o) => {
                let first = format!("{}- ", " ".repeat(col));
                yaml_obj(o, col + 2, Some(first.as_str()), out);
            }
            other => out.push(format!("{}- {}", " ".repeat(col), yaml_scalar(other))),
        }
    }
}

pub(super) fn yaml_scalar(v: &Val) -> String {
    match v {
        Val::Str(s) => json_quote(s),
        Val::Num(n) => n.clone(),
        Val::Bool(b) => b.to_string(),
        Val::Arr(_) | Val::Obj(_) | Val::EmptyGroup => String::new(),
    }
}
