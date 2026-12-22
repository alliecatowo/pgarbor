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
        Kind::Doctype => out.push_str(&n.value),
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
