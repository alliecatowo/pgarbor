//! Writes parsed XML nodes back as text the way libxml2's serializer does.
use super::parser::{Doc, Kind, NodeId};

#[derive(Debug, Clone, Copy)]
pub struct Style {
    /// Indent element-only content by two spaces per level.
    pub format: bool,
    /// Write non-ASCII characters of text nodes as `&#xHH;`.
    pub ascii_text: bool,
    /// Write non-ASCII characters of attribute values as `&#xHH;`.
    pub ascii_attr: bool,
}

fn push_char_ref(out: &mut String, c: char) {
    out.push_str(&format!("&#x{:X};", u32::from(c)));
}

pub fn escape_attr(out: &mut String, s: &str, ascii: bool) {
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            '\r' => out.push_str("&#13;"),
            c if ascii && !c.is_ascii() => push_char_ref(out, c),
            c => out.push(c),
        }
    }
}

fn escape_text(out: &mut String, s: &str, ascii: bool) {
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '\r' => out.push_str("&#13;"),
            c if ascii && !c.is_ascii() => push_char_ref(out, c),
            c => out.push(c),
        }
    }
}

/// Serialize node `id`. `extra_ns` are declarations added to it (for a subtree copied out of a
/// document).
pub fn node(out: &mut String, doc: &Doc, id: NodeId, style: Style, extra_ns: &[(Option<String>, String)]) {
    write(out, doc, id, style, style.format, 0, extra_ns);
}

fn ns_declaration(out: &mut String, prefix: &Option<String>, uri: &str, ascii: bool) {
    out.push_str(" xmlns");
    if let Some(p) = prefix {
        out.push(':');
        out.push_str(p);
    }
    out.push_str("=\"");
    escape_attr(out, uri, ascii);
    out.push('"');
}

fn write(
    out: &mut String,
    doc: &Doc,
    id: NodeId,
    style: Style,
    format: bool,
    level: usize,
    extra_ns: &[(Option<String>, String)],
) {
    let n = &doc.nodes[id];
    match n.kind {
        Kind::Root => {
            for &c in &n.children {
                write(out, doc, c, style, format, level, &[]);
                out.push('\n');
            }
        }
        Kind::Element => {
            let name = n.qname();
            out.push('<');
            out.push_str(&name);
            for (p, uri) in n.ns_decls.iter().chain(extra_ns) {
                ns_declaration(out, p, uri, style.ascii_attr);
            }
            for &a in &n.attrs {
                let attr = &doc.nodes[a];
                out.push(' ');
                out.push_str(&attr.qname());
                out.push_str("=\"");
                escape_attr(out, &attr.value, style.ascii_attr);
                out.push('"');
            }
            if n.children.is_empty() {
                out.push_str("/>");
                return;
            }
            out.push('>');
            let inner = format
                && !n.children.iter().any(|&c| {
                    matches!(doc.nodes[c].kind, Kind::Text | Kind::CData | Kind::EntityRef)
                });
            for &c in &n.children {
                if inner {
                    out.push('\n');
                    out.extend(std::iter::repeat_n(' ', 2 * (level + 1)));
                }
                write(out, doc, c, style, inner, level + 1, &[]);
            }
            if inner {
                out.push('\n');
                out.extend(std::iter::repeat_n(' ', 2 * level));
            }
            out.push_str("</");
            out.push_str(&name);
            out.push('>');
        }
        Kind::Attribute => escape_attr(out, &n.value, style.ascii_attr),
        Kind::Text => escape_text(out, &n.value, style.ascii_text),
        Kind::CData => {
            out.push_str("<![CDATA[");
            out.push_str(&n.value);
            out.push_str("]]>");
        }
        Kind::Comment => {
            out.push_str("<!--");
            out.push_str(&n.value);
            out.push_str("-->");
        }
        Kind::Pi => {
            out.push_str("<?");
            out.push_str(&n.name);
            if !n.value.is_empty() {
                out.push(' ');
                out.push_str(&n.value);
            }
            out.push_str("?>");
        }
        Kind::Doctype => {
            if style.format {
                format_doctype(out, &n.value);
            } else {
                out.push_str(&n.value);
            }
        }
        Kind::EntityRef => {
            out.push('&');
            out.push_str(&n.name);
            out.push(';');
        }
    }
}

/// The namespace declarations a copy of the subtree at `top` needs because they are made by its
/// ancestors, in the order of first use.
pub fn inherited_namespaces(doc: &Doc, top: NodeId) -> Vec<(Option<String>, String)> {
    let mut added: Vec<(Option<String>, String)> = Vec::new();
    let mut stack = vec![top];
    while let Some(id) = stack.pop() {
        let n = &doc.nodes[id];
        if n.kind != Kind::Element {
            continue;
        }
        let mut used: Vec<(Option<String>, &str)> = Vec::new();
        if !n.uri.is_empty() {
            used.push((n.prefix.clone(), &n.uri));
        }
        for &a in &n.attrs {
            let attr = &doc.nodes[a];
            if !attr.uri.is_empty() && attr.prefix.is_some() {
                used.push((attr.prefix.clone(), &attr.uri));
            }
        }
        for (prefix, uri) in used {
            if prefix.as_deref() == Some("xml") || added.iter().any(|(p, _)| *p == prefix) {
                continue;
            }
            // Declared between this node and the copied top?
            let mut at = Some(id);
            let mut declared = false;
            while let Some(i) = at {
                if doc.nodes[i].ns_decls.iter().any(|(p, _)| *p == prefix) {
                    declared = true;
                    break;
                }
                if i == top {
                    break;
                }
                at = doc.nodes[i].parent;
            }
            if !declared {
                added.push((prefix, uri.to_string()));
            }
        }
        stack.extend(n.children.iter().rev());
    }
    added
}

fn skip_ws(s: &str) -> &str {
    s.trim_start_matches([' ', '\t', '\n', '\r'])
}

/// Quote `s` with `"` unless it contains `"`, matching libxml2's `xmlBufWriteQuotedString`.
fn push_quoted(out: &mut String, s: &str) {
    let q = if s.contains('"') { '\'' } else { '"' };
    out.push(q);
    out.push_str(s);
    out.push(q);
}

fn take_quoted(s: &str) -> Option<(&str, &str)> {
    let q = s.chars().next().filter(|&c| c == '"' || c == '\'')?;
    let body = &s[1..];
    let end = body.find(q)?;
    Some((&body[..end], &body[end + 1..]))
}

fn take_token(s: &str) -> (&str, &str) {
    let end = s
        .find([' ', '\t', '\n', '\r', '[', '>'])
        .unwrap_or(s.len());
    (&s[..end], &s[end..])
}

/// Byte length through the closing `>` of a DTD markup declaration, honoring quotes.
fn find_markup_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '>' => return Some(i + 1),
            None => {}
        }
    }
    None
}

/// Format a `<!DOCTYPE ...>` declaration with an internal DTD subset like libxml2's
/// `xmlDtdDumpOutput`: markup declarations end with `\n`; comments and PIs do not; an internal
/// subset with no markup declarations omits `[...]`.
fn format_doctype(out: &mut String, raw: &str) {
    let Some(after_kw) = raw.strip_prefix("<!DOCTYPE") else {
        out.push_str(raw);
        return;
    };
    let rest = skip_ws(after_kw);
    if rest.len() == after_kw.len() {
        out.push_str(raw);
        return;
    }
    let (name, rest) = take_token(rest);
    if name.is_empty() {
        out.push_str(raw);
        return;
    }
    let mut header = String::with_capacity(raw.len());
    header.push_str("<!DOCTYPE ");
    header.push_str(name);
    let mut rest = skip_ws(rest);
    if let Some(after) = rest.strip_prefix("SYSTEM") {
        let Some((sysid, tail)) = take_quoted(skip_ws(after)) else {
            out.push_str(raw);
            return;
        };
        header.push_str(" SYSTEM ");
        push_quoted(&mut header, sysid);
        rest = skip_ws(tail);
    } else if let Some(after) = rest.strip_prefix("PUBLIC") {
        let Some((pubid, after)) = take_quoted(skip_ws(after)) else {
            out.push_str(raw);
            return;
        };
        let Some((sysid, tail)) = take_quoted(skip_ws(after)) else {
            out.push_str(raw);
            return;
        };
        header.push_str(" PUBLIC ");
        push_quoted(&mut header, pubid);
        header.push(' ');
        push_quoted(&mut header, sysid);
        rest = skip_ws(tail);
    }
    let Some(mut s) = rest.strip_prefix('[') else {
        if rest == ">" {
            out.push_str(&header);
            out.push('>');
        } else {
            out.push_str(raw);
        }
        return;
    };
    let mut items: Vec<(&str, bool)> = Vec::new();
    let mut has_decl = false;
    while !s.is_empty() {
        s = skip_ws(s);
        if s.starts_with(']') {
            break;
        }
        if let Some(body) = s.strip_prefix("<!--") {
            let Some(end) = body.find("-->") else {
                out.push_str(raw);
                return;
            };
            let len = 4 + end + 3;
            items.push((&s[..len], false));
            s = &s[len..];
        } else if let Some(body) = s.strip_prefix("<?") {
            let Some(end) = body.find("?>") else {
                out.push_str(raw);
                return;
            };
            let len = 2 + end + 2;
            items.push((&s[..len], false));
            s = &s[len..];
        } else if s.starts_with("<!") {
            let Some(end) = find_markup_end(s) else {
                out.push_str(raw);
                return;
            };
            has_decl = true;
            items.push((&s[..end], true));
            s = &s[end..];
        } else if s.starts_with('%') {
            let Some(end) = s.find(';') else {
                out.push_str(raw);
                return;
            };
            has_decl = true;
            items.push((&s[..end + 1], true));
            s = &s[end + 1..];
        } else {
            out.push_str(raw);
            return;
        }
    }
    out.push_str(&header);
    if !has_decl {
        out.push('>');
        return;
    }
    out.push_str(" [\n");
    for (item, nl) in items {
        out.push_str(item);
        if nl {
            out.push('\n');
        }
    }
    out.push_str("]>");
}
