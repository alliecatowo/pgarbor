//! Non-validating XML 1.0 + Namespaces parser that reports errors the way libxml2 does (the library
//! behind PostgreSQL's xml type): the same messages, in the same order, with the same line numbers and
//! context excerpts. It keeps parsing after a fatal error, because libxml2 reports the follow-up errors
//! too. The document is returned only when there was no error.

/// Index of a node in [`Doc::nodes`]. Nodes are allocated in document order.
pub type NodeId = usize;

/// libxml2's `xmlParserMaxDepth`; it also bounds the recursion of the serializer and of XPath.
const MAX_DEPTH: usize = 256;

pub const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// The document node, or the dummy root of parsed content.
    Root,
    Element,
    Attribute,
    Text,
    CData,
    Comment,
    Pi,
    /// The whole `<!DOCTYPE ...>` declaration, kept as written.
    Doctype,
    /// A reference to an entity declared in the internal DTD subset.
    EntityRef,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub kind: Kind,
    pub parent: Option<NodeId>,
    pub prefix: Option<String>,
    /// Element / attribute local name, PI target, entity name.
    pub name: String,
    /// Namespace URI of an element or attribute ("" = none).
    pub uri: String,
    /// Text of text, CDATA, comment, PI, attribute and doctype nodes; expansion of an entity reference.
    pub value: String,
    pub children: Vec<NodeId>,
    pub attrs: Vec<NodeId>,
    /// Namespace declarations written on this element: (prefix, URI).
    pub ns_decls: Vec<(Option<String>, String)>,
}

impl Node {
    fn new(kind: Kind, parent: Option<NodeId>) -> Node {
        Node {
            kind,
            parent,
            prefix: None,
            name: String::new(),
            uri: String::new(),
            value: String::new(),
            children: Vec::new(),
            attrs: Vec::new(),
            ns_decls: Vec::new(),
        }
    }

    /// The name as written (`prefix:local`).
    pub fn qname(&self) -> String {
        match &self.prefix {
            Some(p) => format!("{p}:{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// A parsed document or content fragment. Node 0 is the root.
#[derive(Debug, Clone)]
pub struct Doc {
    /// libxml2 warnings PostgreSQL passes on: the XML version of a parsed document.
    pub version_warning: Option<String>,
    /// Relative default namespace URIs (reported by XPath).
    pub namespace_warnings: Vec<String>,
    pub nodes: Vec<Node>,
    /// The internal DTD subset declares something that changes the parsed tree (default attributes).
    pub has_attribute_defaults: bool,
    /// The doctype has an internal subset.
    pub has_internal_subset: bool,
}

impl Doc {
    /// Namespace URI bound to `prefix` at element `at`.
    pub fn lookup_ns(&self, mut at: NodeId, prefix: Option<&str>) -> Option<&str> {
        if prefix == Some("xml") {
            return Some(XML_NS);
        }
        loop {
            let node = &self.nodes[at];
            if let Some((_, uri)) = node.ns_decls.iter().find(|(p, _)| p.as_deref() == prefix) {
                return Some(uri);
            }
            at = node.parent?;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Parse a whole document; otherwise balanced content.
    pub document: bool,
    /// Drop ignorable whitespace (libxml2 `keepBlanks = 0`), for re-indentation.
    pub drop_blanks: bool,
    /// Report namespace errors (XPath and XMLTABLE do; the xml type does not).
    pub strict_namespaces: bool,
}

struct Parser<'a> {
    s: &'a str,
    /// Where `s` has its newlines, so that a line number costs no rescan.
    newlines: Vec<usize>,
    pos: usize,
    opts: Options,
    errors: Vec<String>,
    doc: Doc,
    stack: Vec<(NodeId, usize)>,
    entities: Vec<(String, Option<String>)>,
    halted: bool,
    /// `standalone='yes'` in the XML declaration.
    standalone: bool,
    /// The DOCTYPE names an external subset, which may declare entities we cannot see.
    external_subset: bool,
}

/// `Char` of XML 1.0.
pub fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' '..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// `NameStartChar` without the colon.
pub fn is_name_start(c: char) -> bool {
    matches!(c,
        'A'..='Z' | '_' | 'a'..='z' | '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{f6}' | '\u{f8}'..='\u{2ff}'
        | '\u{370}'..='\u{37d}' | '\u{37f}'..='\u{1fff}' | '\u{200c}'..='\u{200d}' | '\u{2070}'..='\u{218f}'
        | '\u{2c00}'..='\u{2fef}' | '\u{3001}'..='\u{d7ff}' | '\u{f900}'..='\u{fdcf}' | '\u{fdf0}'..='\u{fffd}'
        | '\u{10000}'..='\u{effff}')
}

/// `NameChar` without the colon.
pub fn is_name_char(c: char) -> bool {
    is_name_start(c) || matches!(c, '-' | '.' | '0'..='9' | '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')
}

/// Whether the text is a URI reference that libxml2's URI parser accepts: RFC 3986
/// characters, with `%` only before two hex digits. The empty text is accepted.
fn is_valid_uri(uri: &str) -> bool {
    const RESERVED_AND_UNRESERVED: &[u8] = b"-._~:/?#[]@!$&'()*+,;=";
    let bytes = uri.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let hex = |j: usize| bytes.get(j).is_some_and(u8::is_ascii_hexdigit);
            if !(hex(i + 1) && hex(i + 2)) {
                return false;
            }
            i += 3;
            continue;
        }
        if !(b.is_ascii_alphanumeric() || RESERVED_AND_UNRESERVED.contains(&b)) {
            return false;
        }
        i += 1;
    }
    true
}

/// A URI reference without a scheme.
fn is_relative_uri(uri: &str) -> bool {
    let scheme = uri.split_once(':').is_some_and(|(s, _)| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    !uri.is_empty() && !scheme && !uri.contains(char::is_whitespace)
}

/// `line N: message` followed by the source line and a caret, as libxml2 prints it.
fn format_error(s: &str, pos: usize, line_of: usize, message: &str) -> String {
    let buf = s.as_bytes();
    let at = |i: usize| buf.get(i).copied().unwrap_or(0);
    let newline = |i: usize| matches!(at(i), b'\n' | b'\r');
    let mut cur = pos.min(buf.len());
    while cur > 0 && newline(cur) {
        cur -= 1;
    }
    let mut n = 0;
    while n < 79 && cur > 0 && !newline(cur) {
        cur -= 1;
        n += 1;
    }
    if newline(cur) {
        cur += 1;
    }
    let col = pos.saturating_sub(cur).min(79);
    let mut end = cur;
    while end < buf.len() && end - cur < 79 && !newline(end) && buf[end] != 0 {
        end += 1;
    }
    let content = String::from_utf8_lossy(&buf[cur.min(end)..end]).into_owned();
    let mut caret: String = (0..col).map(|i| if at(cur + i) == b'\t' { '\t' } else { ' ' }).collect();
    caret.push('^');
    format!("line {line_of}: {message}\n{content}\n{caret}")
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        self.s.get(self.pos..).unwrap_or("")
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn eof(&self) -> bool {
        self.pos >= self.s.len()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, lit: &str) -> bool {
        if self.rest().starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn skip_blanks(&mut self) -> bool {
        let start = self.pos;
        while self.peek().is_some_and(is_blank) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn line_at(&self, pos: usize) -> usize {
        1 + self.newlines.partition_point(|&newline| newline < pos)
    }

    fn error_at(&mut self, pos: usize, message: impl AsRef<str>) {
        // Past this many errors the text is of no use to anyone.
        if self.errors.len() < 100 {
            let line = self.line_at(pos);
            self.errors.push(format_error(self.s, pos, line, message.as_ref()));
        }
    }

    fn error(&mut self, message: impl AsRef<str>) {
        self.error_at(self.pos, message);
    }

    /// An `NCName` or, with `colons`, a `Name`.
    fn name(&mut self, colons: bool) -> Option<String> {
        let start = self.pos;
        let first = self.peek()?;
        if !(is_name_start(first) || (colons && first == ':')) {
            return None;
        }
        self.bump();
        while self.peek().is_some_and(|c| is_name_char(c) || (colons && c == ':')) {
            self.bump();
        }
        self.s.get(start..self.pos).map(str::to_string)
    }

    /// A qualified name split at its colon; a name that is not a valid QName has no prefix.
    fn qname(&mut self) -> Option<(Option<String>, String)> {
        let full = self.name(true)?;
        match full.split_once(':') {
            Some((p, l)) if !p.is_empty() && !l.is_empty() && !l.contains(':') => {
                Some((Some(p.to_string()), l.to_string()))
            }
            _ => Some((None, full)),
        }
    }

    fn current(&self) -> NodeId {
        self.stack.last().map_or(0, |&(n, _)| n)
    }

    fn add(&mut self, node: Node) -> NodeId {
        let id = self.doc.nodes.len();
        let parent = node.parent;
        let attribute = node.kind == Kind::Attribute;
        self.doc.nodes.push(node);
        if let Some(p) = parent {
            if attribute {
                self.doc.nodes[p].attrs.push(id);
            } else {
                self.doc.nodes[p].children.push(id);
            }
        }
        id
    }

    fn leaf(&mut self, kind: Kind, name: &str, value: &str) {
        let mut node = Node::new(kind, Some(self.current()));
        node.name = name.to_string();
        node.value = value.to_string();
        self.add(node);
    }

    fn add_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let parent = self.current();
        if let Some(&last) = self.doc.nodes[parent].children.last() {
            if self.doc.nodes[last].kind == Kind::Text {
                self.doc.nodes[last].value.push_str(text);
                return;
            }
        }
        self.leaf(Kind::Text, "", text);
    }

    // ---------------------------------------------------------------- references

    /// `&#..;` after the `&`. Returns the character when it is valid.
    fn char_ref(&mut self) -> Option<char> {
        self.pos += 1; // '#'
        let hex = self.eat("x");
        let start = self.pos;
        while self.peek().is_some_and(|c| if hex { c.is_ascii_hexdigit() } else { c.is_ascii_digit() }) {
            self.pos += 1;
        }
        let digits = self.s.get(start..self.pos).unwrap_or("");
        if digits.is_empty() || !self.eat(";") {
            let what = if hex { "hexadecimal" } else { "decimal" };
            self.error(format!("xmlParseCharRef: invalid {what} value"));
            return None;
        }
        let value = u32::from_str_radix(digits, if hex { 16 } else { 10 }).unwrap_or(u32::MAX);
        match char::from_u32(value).filter(|&c| is_xml_char(c)) {
            Some(c) => Some(c),
            None => {
                self.error(format!("xmlParseCharRef: invalid xmlChar value {value}"));
                None
            }
        }
    }

    /// A reference starting at `&`, in content (`in_attr` false) or in an attribute value.
    fn reference(&mut self, in_attr: bool, out: &mut String) {
        self.pos += 1;
        if self.peek() == Some('#') {
            if let Some(c) = self.char_ref() {
                out.push(c);
            }
            return;
        }
        let Some(name) = self.name(true) else {
            self.error("xmlParseEntityRef: no name");
            return;
        };
        if !self.eat(";") {
            self.error("EntityRef: expecting ';'");
            return;
        }
        let predefined = match name.as_str() {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "apos" => Some('\''),
            "quot" => Some('"'),
            _ => None,
        };
        if let Some(c) = predefined {
            out.push(c);
            return;
        }
        match self.entities.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone()) {
            Some(value) => {
                if in_attr {
                    match value {
                        Some(v) => out.push_str(&v),
                        None => self.error(format!("Attribute references external entity '{name}'")),
                    }
                } else {
                    let text = std::mem::take(out);
                    self.add_text(&text);
                    self.leaf(Kind::EntityRef, &name, value.as_deref().unwrap_or(""));
                }
            }
            None if self.standalone || !self.external_subset => {
                self.error(format!("Entity '{name}' not defined"));
            }
            None => {
                // With an external subset libxml2 only warns, and PostgreSQL drops that
                // warning, so the reference stays as written.
                if !in_attr {
                    let text = std::mem::take(out);
                    self.add_text(&text);
                    self.leaf(Kind::EntityRef, &name, "");
                }
            }
        }
    }

    // ---------------------------------------------------------------- markup

    fn comment(&mut self) {
        self.pos += 4;
        let start = self.pos;
        loop {
            let Some(i) = self.rest().find("--") else {
                self.pos = self.s.len();
                self.error("Comment not terminated ");
                return;
            };
            self.check_chars(self.pos, self.pos + i);
            self.pos += i;
            if self.rest().starts_with("-->") {
                let body = self.s.get(start..self.pos).unwrap_or("").to_string();
                self.pos += 3;
                self.leaf(Kind::Comment, "", &normalize_eol(&body));
                return;
            }
            let mut seen = String::new();
            for c in self.s.get(start..self.pos).unwrap_or("").chars() {
                if seen.len() + c.len_utf8() > 50 {
                    break;
                }
                seen.push(c);
            }
            self.error(format!("Double hyphen within comment: <!--{seen}"));
            self.pos += 2;
        }
    }

    fn check_chars(&mut self, from: usize, to: usize) {
        let text = self.s.get(from..to).unwrap_or("");
        for (i, c) in text.char_indices() {
            if !is_xml_char(c) {
                self.error_at(from + i, format!("PCDATA invalid Char value {}", u32::from(c)));
            }
        }
    }

    fn pi(&mut self) {
        self.pos += 2;
        let Some(target) = self.name(true) else {
            self.error("xmlParsePI : no target name");
            return;
        };
        if target.eq_ignore_ascii_case("xml") {
            if target == "xml" {
                self.error("XML declaration allowed only at the start of the document");
            } else {
                self.error("xmlParsePITarget: invalid name prefix 'xml'");
            }
        }
        if self.eat("?>") {
            self.leaf(Kind::Pi, &target, "");
            return;
        }
        if !self.skip_blanks() {
            self.error(format!("ParsePI: PI {target} space expected"));
        }
        match self.rest().find("?>") {
            Some(i) => {
                self.check_chars(self.pos, self.pos + i);
                let body = self.rest().get(..i).unwrap_or("").to_string();
                self.pos += i + 2;
                self.leaf(Kind::Pi, &target, &normalize_eol(&body));
            }
            None => {
                self.pos = self.s.len();
                self.error(format!("ParsePI: PI {target} never end ..."));
            }
        }
    }

    fn cdata(&mut self) {
        self.pos += 9;
        match self.rest().find("]]>") {
            Some(i) => {
                self.check_chars(self.pos, self.pos + i);
                let body = self.rest().get(..i).unwrap_or("").to_string();
                self.pos += i + 3;
                self.leaf(Kind::CData, "", &normalize_eol(&body));
            }
            None => {
                self.pos = self.s.len();
                self.error("Unregistered error message");
            }
        }
    }

    /// Whether whitespace that ends at the current position is ignorable (libxml2 `areBlanks`).
    fn ignorable(&self) -> bool {
        if !self.rest().starts_with('<') {
            return false;
        }
        let parent = &self.doc.nodes[self.current()];
        if parent.children.is_empty() && self.rest().starts_with("</") {
            return false;
        }
        let text = |id: Option<&NodeId>| id.is_some_and(|&i| self.doc.nodes[i].kind == Kind::Text);
        !text(parent.children.last()) && !text(parent.children.first())
    }

    fn char_data(&mut self) {
        let start = self.pos;
        let mut line_start = self.pos;
        let mut text = String::new();
        while let Some(c) = self.peek() {
            if c == '<' || c == '&' {
                break;
            }
            if self.rest().starts_with("]]>") {
                self.error_at(line_start, "Sequence ']]>' not allowed in content");
            }
            if !is_xml_char(c) {
                self.error(format!("PCDATA invalid Char value {}", u32::from(c)));
                self.bump();
                continue;
            }
            self.bump();
            if c == '\n' {
                line_start = self.pos;
            }
            text.push(c);
        }
        if self.pos == start {
            return;
        }
        let blank = text.chars().all(is_blank);
        if blank && self.opts.drop_blanks && self.ignorable() {
            return;
        }
        self.add_text(&normalize_eol(&text));
    }

    fn attribute_value(&mut self) -> Option<String> {
        let quote = match self.peek() {
            Some(q @ ('"' | '\'')) => q,
            _ => {
                self.error("AttValue: \" or ' expected");
                return None;
            }
        };
        self.pos += 1;
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if c == quote {
                self.pos += 1;
                return Some(out);
            }
            match c {
                '<' => {
                    self.error("Unescaped '<' not allowed in attributes values");
                    return None;
                }
                '&' => self.reference(true, &mut out),
                '\r' => {
                    self.pos += 1;
                    self.eat("\n");
                    out.push(' ');
                }
                '\n' | '\t' => {
                    self.pos += 1;
                    out.push(' ');
                }
                c => {
                    if !is_xml_char(c) {
                        self.error(format!("PCDATA invalid Char value {}", u32::from(c)));
                    }
                    self.bump();
                    out.push(c);
                }
            }
        }
        self.error("AttValue: ' expected");
        None
    }

    /// A start tag at `<`. Pushes the element when its content follows.
    fn start_tag(&mut self) {
        let tag_line = self.line_at(self.pos);
        self.pos += 1;
        let Some((prefix, local)) = self.qname() else {
            self.error("StartTag: invalid element name");
            return;
        };
        let written = match &prefix {
            Some(p) => format!("{p}:{local}"),
            None => local.clone(),
        };
        // (prefix, local, value)
        let mut attrs: Vec<(Option<String>, String, String)> = Vec::new();
        let mut redefined: Vec<String> = Vec::new();
        let mut ns_decls: Vec<(Option<String>, String)> = Vec::new();
        self.skip_blanks();
        while !self.eof() && !self.rest().starts_with('>') && !self.rest().starts_with("/>") {
            match self.qname() {
                None => self.error("error parsing attribute name"),
                Some((ap, al)) => {
                    let shown = match &ap {
                        Some(p) => format!("{p}:{al}"),
                        None => al.clone(),
                    };
                    let save = self.pos;
                    self.skip_blanks();
                    if self.eat("=") {
                        self.skip_blanks();
                        if let Some(value) = self.attribute_value() {
                            let declaration = match (&ap, al.as_str()) {
                                (None, "xmlns") => Some(None),
                                (Some(p), _) if p == "xmlns" => Some(Some(al.clone())),
                                _ => None,
                            };
                            match declaration {
                                Some(p) => {
                                    // Namespace errors count only for the callers that check namespaces.
                                    if !is_valid_uri(&value) {
                                        if self.opts.strict_namespaces {
                                            let message = match &p {
                                                None => format!("xmlns: '{value}' is not a valid URI"),
                                                Some(prefix) => format!("xmlns:{prefix}: '{value}' is not a valid URI"),
                                            };
                                            self.error(message);
                                        }
                                    } else if p.is_none() && is_relative_uri(&value) {
                                        let message = format!("xmlns: URI {value} is not absolute");
                                        let line = self.line_at(self.pos);
                                        let warning = format_error(self.s, self.pos, line, &message);
                                        self.doc.namespace_warnings.push(warning);
                                    }
                                    if ns_decls.iter().any(|(q, _)| *q == p) {
                                        redefined.push(shown);
                                    } else {
                                        ns_decls.push((p, value));
                                    }
                                }
                                None => {
                                    if attrs.iter().any(|a| a.0 == ap && a.1 == al) {
                                        redefined.push(shown);
                                    } else {
                                        attrs.push((ap, al, value));
                                    }
                                }
                            }
                        }
                    } else {
                        self.pos = save;
                        self.skip_blanks();
                        self.error(format!("Specification mandates value for attribute {shown}"));
                    }
                }
            }
            if self.rest().starts_with('>') || self.rest().starts_with("/>") {
                break;
            }
            if !self.skip_blanks() {
                self.error("attributes construct error");
                break;
            }
        }
        for name in redefined {
            self.error(format!("Attribute {name} redefined"));
        }

        let parent = self.current();
        let mut node = Node::new(Kind::Element, Some(parent));
        node.prefix = prefix.clone();
        node.name = local.clone();
        node.ns_decls = ns_decls;
        // The element is attached only when its start tag is complete.
        let complete = self.rest().starts_with('>') || self.rest().starts_with("/>");
        let id = if complete { self.add(node) } else { self.doc.nodes.len() };
        if complete {
            match self.doc.lookup_ns(id, prefix.as_deref()) {
                Some(uri) => self.doc.nodes[id].uri = uri.to_string(),
                None => {
                    if let Some(p) = &prefix {
                        if self.opts.strict_namespaces {
                            self.error(format!("Namespace prefix {p} on {local} is not defined"));
                        }
                        self.doc.nodes[id].prefix = None;
                        self.doc.nodes[id].name = written.clone();
                    }
                }
            }
            for (ap, al, value) in attrs {
                let mut attr = Node::new(Kind::Attribute, Some(id));
                attr.name = al.clone();
                attr.value = value;
                if let Some(p) = &ap {
                    match self.doc.lookup_ns(id, Some(p)) {
                        Some(uri) => {
                            attr.uri = uri.to_string();
                            attr.prefix = ap.clone();
                        }
                        None => {
                            if self.opts.strict_namespaces {
                                self.error(format!("Namespace prefix {p} for {al} on {local} is not defined"));
                            }
                            attr.name = format!("{p}:{al}");
                        }
                    }
                }
                self.add(attr);
            }
        }

        if self.eat("/>") {
            return;
        }
        if self.eat(">") {
            if self.stack.len() >= MAX_DEPTH {
                self.error(format!("Excessive depth in document: {MAX_DEPTH} use XML_PARSE_HUGE option"));
                self.halted = true;
                return;
            }
            self.stack.push((id, tag_line));
            return;
        }
        self.error(format!("Couldn't find end of Start Tag {written} line {tag_line}"));
    }

    fn end_tag(&mut self) {
        let Some(&(id, line)) = self.stack.last() else { return };
        self.pos += 2;
        let open = self.doc.nodes[id].qname();
        let after = self.rest().get(open.len()..);
        let matched = self.rest().starts_with(&open)
            && after.and_then(|a| a.chars().next()).is_none_or(|c| !(is_name_char(c) || c == ':'));
        let found = if matched {
            self.pos += open.len();
            None
        } else {
            Some(self.name(true).unwrap_or_else(|| "unparsable".to_string()))
        };
        self.skip_blanks();
        if !self.eat(">") {
            self.error("expected '>'");
        }
        if let Some(found) = found {
            self.error(format!("Opening and ending tag mismatch: {open} line {line} and {found}"));
        }
        self.stack.pop();
    }

    /// Element content. With `floor` 0 this parses a balanced chunk, otherwise it stops once the
    /// element stack is back below `floor`.
    fn content(&mut self, floor: usize) {
        while !self.eof() && !self.halted && self.stack.len() >= floor {
            if self.rest().starts_with("<?") {
                self.pi();
            } else if self.rest().starts_with("<![CDATA[") {
                self.cdata();
            } else if self.rest().starts_with("<!--") {
                self.comment();
            } else if self.rest().starts_with("</") {
                if self.stack.is_empty() {
                    break;
                }
                self.end_tag();
            } else if self.rest().starts_with('<') {
                self.start_tag();
            } else if self.rest().starts_with('&') {
                let mut out = String::new();
                self.reference(false, &mut out);
                self.add_text(&out);
            } else {
                self.char_data();
            }
        }
        if self.eof() && !self.halted && !self.stack.is_empty() && self.stack.len() >= floor {
            let (id, line) = self.stack[self.stack.len() - 1];
            let name = self.doc.nodes[id].qname();
            self.error(format!("Premature end of data in tag {name} line {line}"));
        }
    }

    fn misc(&mut self) {
        loop {
            self.skip_blanks();
            if self.rest().starts_with("<?") {
                self.pi();
            } else if self.rest().starts_with("<!--") {
                self.comment();
            } else {
                return;
            }
        }
    }

    // ---------------------------------------------------------------- prolog

    fn quoted(&mut self) -> Option<&'a str> {
        let quote = match self.peek() {
            Some(q @ ('"' | '\'')) => q,
            _ => return None,
        };
        let body = self.rest().get(1..)?;
        let end = body.find(quote)?;
        self.pos += end + 2;
        body.get(..end)
    }

    fn pseudo_attribute(&mut self, name: &str) -> Option<&'a str> {
        if !self.eat(name) {
            return None;
        }
        self.skip_blanks();
        if !self.eat("=") {
            self.error("expected '='");
            return None;
        }
        self.skip_blanks();
        self.quoted()
    }

    /// The XML declaration of a document. Returns false when parsing cannot go on.
    fn xml_decl(&mut self) -> bool {
        self.pos += 5;
        self.skip_blanks();
        match self.pseudo_attribute("version") {
            Some(v) if v == "1.0" => {}
            Some(v) if v.starts_with("1.") => {
                let message = format!("Unsupported version '{v}'");
                let line = self.line_at(self.pos);
                self.doc.version_warning = Some(format_error(self.s, self.pos, line, &message));
            }
            Some(v) => {
                self.error(format!("Unsupported version '{v}'"));
            }
            None => {
                self.error("Malformed declaration expecting version");
                return false;
            }
        }
        let mut blank = self.skip_blanks();
        if self.rest().starts_with("encoding") {
            if !blank {
                self.error("Blank needed here");
            }
            if let Some(enc) = self.pseudo_attribute("encoding") {
                if !known_encoding(enc) {
                    self.error(format!("Unsupported encoding {enc}"));
                    return false;
                }
            }
            blank = self.skip_blanks();
        }
        if self.rest().starts_with("standalone") {
            if !blank {
                self.error("Blank needed here");
            }
            self.pos += "standalone".len();
            self.skip_blanks();
            if !self.eat("=") {
                self.error("expected '='");
            }
            self.skip_blanks();
            let quote = self.peek().filter(|c| matches!(c, '"' | '\''));
            if let Some(q) = quote {
                self.pos += 1;
                if self.eat("yes") {
                    self.standalone = true;
                } else if !self.eat("no") {
                    self.error("standalone accepts only 'yes' or 'no'");
                }
                if self.peek() == Some(q) {
                    self.pos += 1;
                } else {
                    self.error("String not closed expecting \" or '");
                }
            } else {
                self.error("String not started expecting ' or \"");
            }
        }
        self.skip_blanks();
        if !self.eat("?>") {
            self.error("parsing XML declaration: '?>' expected");
            match self.rest().find('>') {
                Some(i) => self.pos += i + 1,
                None => self.pos = self.s.len(),
            }
        }
        true
    }

    fn doctype(&mut self) {
        let start = self.pos;
        self.pos += "<!DOCTYPE".len();
        self.skip_blanks();
        if self.name(true).is_none() {
            self.error("xmlParseDocTypeDecl : no DOCTYPE name !");
        }
        self.skip_blanks();
        if self.eat("SYSTEM") {
            self.external_subset = true;
            self.skip_blanks();
            if self.quoted().is_none() {
                self.error("SystemLiteral \" or ' expected");
            }
        } else if self.eat("PUBLIC") {
            self.external_subset = true;
            self.skip_blanks();
            if self.quoted().is_none() {
                self.error("PublicLiteral \" or ' expected");
            }
            self.skip_blanks();
            if self.quoted().is_none() {
                self.error("SystemLiteral \" or ' expected");
            }
        }
        self.skip_blanks();
        if self.eat("[") {
            self.doc.has_internal_subset = true;
            self.internal_subset();
            self.skip_blanks();
        }
        if !self.eat(">") {
            self.error("DOCTYPE improperly terminated");
            self.halted = true;
            return;
        }
        let raw = self.s.get(start..self.pos).unwrap_or("").to_string();
        self.leaf(Kind::Doctype, "", &raw);
    }

    fn internal_subset(&mut self) {
        loop {
            self.skip_blanks();
            if self.eof() || self.eat("]") {
                return;
            }
            if self.rest().starts_with("<!--") {
                let mark = self.doc.nodes[0].children.len();
                self.comment();
                self.doc.nodes[0].children.truncate(mark);
            } else if self.rest().starts_with("<?") {
                let mark = self.doc.nodes[0].children.len();
                self.pi();
                self.doc.nodes[0].children.truncate(mark);
            } else if self.eat("<!ENTITY") {
                self.entity_decl();
            } else if self.rest().starts_with("<!") {
                let attlist = self.rest().starts_with("<!ATTLIST");
                // Skip the declaration, honouring quoted literals.
                let mut quote = None;
                while let Some(c) = self.bump() {
                    match quote {
                        Some(q) if c == q => quote = None,
                        Some(_) => {}
                        None if c == '"' || c == '\'' => {
                            quote = Some(c);
                            if attlist {
                                self.doc.has_attribute_defaults = true;
                            }
                        }
                        None if c == '>' => break,
                        None => {}
                    }
                }
            } else if self.eat("%") {
                let _ = self.name(true);
                self.eat(";");
            } else {
                self.error("xmlParseInternalSubset: error detected in Markup declaration");
                self.halted = true;
                return;
            }
        }
    }

    fn entity_decl(&mut self) {
        self.skip_blanks();
        let parameter = self.eat("%");
        self.skip_blanks();
        let name = self.name(true);
        self.skip_blanks();
        let value = if self.peek().is_some_and(|c| c == '"' || c == '\'') {
            self.quoted().map(str::to_string)
        } else {
            None
        };
        let mut quote = None;
        while let Some(c) = self.bump() {
            match quote {
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None if c == '"' || c == '\'' => quote = Some(c),
                None if c == '>' => break,
                None => {}
            }
        }
        if let Some(name) = name {
            if !parameter && !self.entities.iter().any(|(n, _)| *n == name) {
                self.entities.push((name, value));
            }
        }
    }

    fn document(&mut self) {
        if self.s.is_empty() {
            self.error("switching encoding : no input");
            self.error("Document is empty");
            return;
        }
        if self.rest().starts_with("<?xml") && self.s[5..].chars().next().is_some_and(is_blank) && !self.xml_decl() {
            return;
        }
        self.misc();
        if self.rest().starts_with("<!DOCTYPE") {
            self.doctype();
            self.misc();
        }
        if self.halted {
            return;
        }
        if !self.rest().starts_with('<') {
            self.error("Start tag expected, '<' not found");
            return;
        }
        self.start_tag();
        if !self.stack.is_empty() {
            self.content(1);
        }
        if self.halted {
            return;
        }
        self.misc();
        if !self.eof() {
            self.error("Extra content at the end of the document");
        }
    }

    fn chunk(&mut self) {
        self.content(0);
        if self.stack.is_empty() && !self.halted && self.rest().starts_with("</") {
            self.error("chunk is not well balanced");
        }
    }
}

/// XML 1.0 end-of-line handling: CR LF and a lone CR read as LF.
fn normalize_eol(s: &str) -> String {
    if s.contains('\r') {
        s.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        s.to_string()
    }
}

/// Encoding names accepted in a declaration (the value is otherwise ignored: the data is already
/// in the server encoding).
fn known_encoding(name: &str) -> bool {
    let n = name.to_ascii_uppercase().replace('_', "-");
    const NAMES: &[&str] = &[
        "UTF-8", "UTF8", "UTF-16", "UTF-16LE", "UTF-16BE", "UCS-2", "UCS-4", "UTF-32", "US-ASCII", "ASCII",
        "SJIS", "SHIFT-JIS", "SHIFT-JISX0213", "EUC-JP", "EUC-KR", "EUC-CN", "EUC-TW", "GB2312", "GB18030",
        "GBK", "BIG5", "BIG5-HKSCS", "ISO-2022-JP", "KOI8-R", "KOI8-U", "TIS-620", "CP866", "LATIN1",
    ];
    NAMES.contains(&n.as_str())
        || n.strip_prefix("ISO-8859-").is_some_and(|d| d.parse::<u8>().is_ok_and(|d| (1..=16).contains(&d) && d != 12))
        || n.strip_prefix("WINDOWS-").or_else(|| n.strip_prefix("CP")).is_some_and(|d| {
            d.parse::<u16>().is_ok_and(|d| (1250..=1258).contains(&d) || d == 932 || d == 936 || d == 949 || d == 950)
        })
}

/// Parse `text`. `Err` holds the libxml2-style error report.
pub fn parse(text: &str, opts: Options) -> Result<Doc, String> {
    let mut p = Parser {
        s: text,
        newlines: text.match_indices('\n').map(|(i, _)| i).collect(),
        pos: 0,
        opts,
        errors: Vec::new(),
        doc: Doc { version_warning: None, namespace_warnings: Vec::new(), nodes: vec![Node::new(Kind::Root, None)], has_attribute_defaults: false, has_internal_subset: false },
        stack: Vec::new(),
        entities: Vec::new(),
        halted: false,
        standalone: false,
        external_subset: false,
    };
    if opts.document {
        p.document();
    } else {
        p.chunk();
    }
    if p.errors.is_empty() {
        Ok(p.doc)
    } else {
        Err(p.errors.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line number must not cost a rescan of the document: many elements stay linear.
    #[test]
    fn line_numbers_of_many_elements() {
        let count = 200_000;
        let body = "<x xmlns=\"relative\"/>\n".repeat(count);
        let text = format!("<r>\n{body}</r>");
        let doc = parse(&text, Options { document: true, drop_blanks: false, strict_namespaces: false }).expect("well formed");
        assert_eq!(doc.namespace_warnings.len(), count);
        assert!(doc.namespace_warnings[0].starts_with("line 2: xmlns: URI relative is not absolute\n"));
        assert!(doc.namespace_warnings[count - 1].starts_with(&format!("line {}: ", count + 1)));
    }

    fn opts(strict_namespaces: bool) -> Options {
        Options { document: true, drop_blanks: false, strict_namespaces }
    }

    /// PostgreSQL 18.6: an entity declared by an external subset is accepted without a
    /// declaration; without one it is "Entity 'nbsp' not defined".
    #[test]
    fn undeclared_entity_depends_on_external_subset() {
        let external = "<!DOCTYPE chapter PUBLIC \"-//OASIS//DTD DocBook XML V4.1.2//EN\" \"http://www.oasis-open.org/docbook/xml/4.1.2/docbookx.dtd\"><chapter>&nbsp;</chapter>";
        assert!(parse(external, opts(false)).is_ok());
        let internal = "<chapter>&nbsp;</chapter>";
        let err = parse(internal, opts(false)).err().unwrap_or_default();
        assert!(err.contains("Entity 'nbsp' not defined"), "{err}");
        let standalone = "<?xml version=\"1.0\" standalone=\"yes\"?>".to_string() + external;
        assert!(parse(&standalone, opts(false)).is_err());
    }

    /// PostgreSQL 18.6: `xmlns='&lt;'` is not a valid URI. xpath() reports it, xmlparse() does not.
    #[test]
    fn invalid_namespace_uri_is_an_error_only_when_namespaces_are_checked() {
        let text = "<invalidns xmlns='&lt;'/>";
        assert!(parse(text, opts(false)).is_ok());
        let err = parse(text, opts(true)).err().unwrap_or_default();
        assert!(err.contains("xmlns: '<' is not a valid URI"), "{err}");
        assert!(is_valid_uri("http://example.com/a%20b?c#d"));
        assert!(is_valid_uri(""));
        assert!(!is_valid_uri("a b"));
        assert!(!is_valid_uri("%zz"));
    }
}
