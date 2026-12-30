use super::*;

impl<'a> Parser<'a> {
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
            Some("1.0") => {}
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
            if let Some(enc) = self.pseudo_attribute("encoding")
                && !known_encoding(enc) {
                    self.error(format!("Unsupported encoding {enc}"));
                    return false;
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
        let raw = self.s.get(start..self.pos).unwrap_or("");
        self.leaf(Kind::Doctype, "", &normalize_eol(raw));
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
        if let Some(name) = name
            && !parameter && !self.entities.iter().any(|(n, _)| *n == name) {
                self.entities.push((name, value));
            }
    }

    pub(super) fn document(&mut self) {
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

    pub(super) fn chunk(&mut self) {
        self.content(0);
        if self.stack.is_empty() && !self.halted && self.rest().starts_with("</") {
            self.error("chunk is not well balanced");
        }
    }
}

/// XML 1.0 end-of-line handling: CR LF and a lone CR read as LF.
pub(super) fn normalize_eol(s: &str) -> String {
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
