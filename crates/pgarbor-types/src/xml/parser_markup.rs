use super::*;

impl<'a> Parser<'a> {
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
    pub(super) fn reference(&mut self, in_attr: bool, out: &mut String) {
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

    pub(super) fn comment(&mut self) {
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

    pub(super) fn pi(&mut self) {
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

    pub(super) fn cdata(&mut self) {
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

    pub(super) fn char_data(&mut self) {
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

    pub(super) fn attribute_value(&mut self) -> Option<String> {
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
}
