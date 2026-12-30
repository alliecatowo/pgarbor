//! Parsing SQL type name strings and formatting type OIDs (`format_type`).

use super::*;

// ---------------------------------------------------------------------------------------------
// parse_type_string
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    Quoted(String),
    Int(i32),
    LParen,
    RParen,
    Comma,
    LBracket,
    RBracket,
    Dot,
}

fn tok_text(t: &Tok) -> String {
    match t {
        Tok::Word(w) => w.clone(),
        Tok::Quoted(q) => format!("\"{q}\""),
        Tok::Int(i) => i.to_string(),
        Tok::LParen => "(".into(),
        Tok::RParen => ")".into(),
        Tok::Comma => ",".into(),
        Tok::LBracket => "[".into(),
        Tok::RBracket => "]".into(),
        Tok::Dot => ".".into(),
    }
}

/// Tokens of a type string, each with the character offset where it starts (for error positions).
fn tokenize(s: &str) -> Result<(Vec<Tok>, Vec<usize>)> {
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    let mut starts = Vec::new();
    while i < b.len() {
        let c = b[i];
        let (start, before) = (i, out.len());
        if c.is_whitespace() {
            i += 1;
        } else if c == '(' {
            out.push(Tok::LParen);
            i += 1;
        } else if c == ')' {
            out.push(Tok::RParen);
            i += 1;
        } else if c == ',' {
            out.push(Tok::Comma);
            i += 1;
        } else if c == '[' {
            out.push(Tok::LBracket);
            i += 1;
        } else if c == ']' {
            out.push(Tok::RBracket);
            i += 1;
        } else if c == '.' {
            out.push(Tok::Dot);
            i += 1;
        } else if c == '"' {
            let mut j = i + 1;
            let mut buf = String::new();
            loop {
                if j >= b.len() {
                    return Err(syntax_err("unterminated quoted identifier"));
                }
                if b[j] == '"' {
                    if j + 1 < b.len() && b[j + 1] == '"' {
                        buf.push('"');
                        j += 2;
                        continue;
                    }
                    break;
                }
                buf.push(b[j]);
                j += 1;
            }
            if buf.is_empty() {
                return Err(syntax_err("zero-length delimited identifier at or near \"\"\"\""));
            }
            out.push(Tok::Quoted(buf));
            i = j + 1;
        } else if c.is_ascii_digit() || ((c == '-' || c == '+') && i + 1 < b.len() && b[i + 1].is_ascii_digit()) {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let txt: String = b[i..j].iter().collect();
            let v: i64 = txt.parse().map_err(|_| syntax_err(format!("syntax error at or near \"{txt}\"")))?;
            if v > i32::MAX as i64 || v < i32::MIN as i64 {
                return Err(syntax_err(format!("syntax error at or near \"{txt}\"")));
            }
            out.push(Tok::Int(v as i32));
            i = j;
        } else if c.is_alphabetic() || c == '_' || !c.is_ascii() {
            let mut j = i + 1;
            while j < b.len() && (b[j].is_alphanumeric() || b[j] == '_' || b[j] == '$' || !b[j].is_ascii()) {
                j += 1;
            }
            let w: String = b[i..j].iter().collect();
            out.push(Tok::Word(w.to_lowercase()));
            i = j;
        } else {
            return Err(syntax_err(format!("syntax error at or near \"{c}\"")));
        }
        if out.len() > before {
            starts.push(start);
        }
    }
    Ok((out, starts))
}

struct Parser {
    toks: Vec<Tok>,
    /// Character offset of each token in the type string.
    starts: Vec<usize>,
    /// The type string, to quote a token in an error as it was written.
    src: Vec<char>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn peek_word(&self) -> Option<&str> {
        match self.toks.get(self.pos) {
            Some(Tok::Word(w)) => Some(w.as_str()),
            _ => None,
        }
    }
    fn eat_word(&mut self, w: &str) -> bool {
        if self.peek_word() == Some(w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn err_here(&self) -> PgError {
        match self.peek() {
            Some(t) => {
                let written = match (t, self.starts.get(self.pos)) {
                    (Tok::Word(w), Some(&start)) => self.src.iter().skip(start).take(w.chars().count()).collect(),
                    _ => tok_text(t),
                };
                let err = syntax_err(format!("syntax error at or near \"{written}\""));
                match self.starts.get(self.pos) {
                    Some(start) => err.with_position(u32::try_from(start + 1).unwrap_or(u32::MAX)),
                    None => err,
                }
            }
            None => syntax_err("syntax error at end of input"),
        }
    }
    fn expect_word(&mut self, w: &str) -> Result<()> {
        if self.eat_word(w) {
            Ok(())
        } else {
            Err(self.err_here())
        }
    }
    /// Optional `( int [, int]* )`.
    fn mods_opt(&mut self) -> Result<Vec<i32>> {
        let mut v = Vec::new();
        if self.peek() != Some(&Tok::LParen) {
            return Ok(v);
        }
        self.pos += 1;
        loop {
            match self.peek() {
                Some(Tok::Int(i)) => {
                    v.push(*i);
                    self.pos += 1;
                }
                _ => return Err(self.err_here()),
            }
            match self.peek() {
                Some(Tok::Comma) => self.pos += 1,
                Some(Tok::RParen) => {
                    self.pos += 1;
                    return Ok(v);
                }
                _ => return Err(self.err_here()),
            }
        }
    }
    /// Type modifiers of a generic type name (PG `opt_type_modifiers`, an `expr_list`): integers are
    /// kept; an identifier or any other expression is reported as deferred, not as a syntax error.
    fn mods_generic(&mut self) -> Result<(Vec<i32>, Option<Box<DeferredTypmod>>)> {
        let mut v = Vec::new();
        let mut deferred = None;
        if self.peek() != Some(&Tok::LParen) {
            return Ok((v, deferred));
        }
        self.pos += 1;
        loop {
            let start = self.pos;
            let mut depth = 0usize;
            loop {
                match self.peek() {
                    None => return Err(self.err_here()),
                    Some(Tok::LParen) => depth += 1,
                    Some(Tok::RParen) if depth == 0 => break,
                    Some(Tok::RParen) => depth -= 1,
                    Some(Tok::Comma) if depth == 0 => break,
                    Some(_) => {}
                }
                self.pos += 1;
            }
            match &self.toks[start..self.pos] {
                [] => return Err(self.err_here()),
                [Tok::Int(i)] => v.push(*i),
                [Tok::Word(w)] => { deferred.get_or_insert(Box::new(DeferredTypmod::Identifier(w.clone()))); }
                [Tok::Quoted(q)] => { deferred.get_or_insert(Box::new(DeferredTypmod::Identifier(q.clone()))); }
                _ => deferred = Some(Box::new(DeferredTypmod::Expression)),
            }
            match self.peek() {
                Some(Tok::Comma) => self.pos += 1,
                Some(Tok::RParen) => {
                    self.pos += 1;
                    return Ok((v, deferred));
                }
                _ => return Err(self.err_here()),
            }
        }
    }
    /// Index (0 = year .. 5 = second) of the interval field word at the cursor.
    fn interval_field(&self) -> Option<usize> {
        match self.peek_word() {
            Some("year") => Some(0),
            Some("month") => Some(1),
            Some("day") => Some(2),
            Some("hour") => Some(3),
            Some("minute") => Some(4),
            Some("second") => Some(5),
            _ => None,
        }
    }
    /// `[ int ]` after an `[` has been seen at the cursor; consumes through `]`.
    fn bracket_suffix(&mut self) -> Result<()> {
        self.pos += 1;
        if let Some(Tok::Int(_)) = self.peek() {
            self.pos += 1;
        }
        if self.peek() != Some(&Tok::RBracket) {
            return Err(self.err_here());
        }
        self.pos += 1;
        Ok(())
    }
}

/// PostgreSQL's fully reserved key words.
const RESERVED_KEYWORDS: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric", "both", "case", "cast", "check",
    "collate", "column", "constraint", "create", "current_catalog", "current_date", "current_role", "current_time",
    "current_timestamp", "current_user", "default", "deferrable", "desc", "distinct", "do", "else", "end", "except",
    "false", "fetch", "for", "foreign", "from", "grant", "group", "having", "in", "initially", "intersect", "into",
    "lateral", "leading", "limit", "localtime", "localtimestamp", "not", "null", "offset", "on", "only", "or",
    "order", "placing", "primary", "references", "returning", "select", "session_user", "some", "symmetric",
    "system_user", "table", "then", "to", "trailing", "true", "union", "unique", "user", "using", "variadic", "when",
    "where", "window", "with",
];

/// Keyword type names whose PG grammar takes only integer type modifiers (`Iconst`) or none at all:
/// their modifiers are read as integers, while every other name takes expression modifiers.
const INT_TYPMOD_ONLY_NAMES: &[&str] = &[
    "char", "character", "character varying", "varchar", "nchar", "national character",
    "float", "time", "timestamp", "interval", "int", "integer", "smallint", "bigint", "real", "double precision",
    "boolean",
];

fn parse_type_name(s: &str) -> Result<TypeName> {
    let (toks, starts) = tokenize(s)?;
    let mut p = Parser { toks, starts, src: s.chars().collect(), pos: 0 };
    let mut parts: Vec<(String, bool)> = Vec::new();
    loop {
        match p.peek().cloned() {
            // A reserved key word cannot start a type name.
            Some(Tok::Word(w)) if parts.is_empty() && RESERVED_KEYWORDS.contains(&w.as_str()) => return Err(p.err_here()),
            Some(Tok::Word(w)) => parts.push((w, false)),
            Some(Tok::Quoted(q)) => parts.push((q, true)),
            _ => return Err(p.err_here()),
        }
        p.pos += 1;
        if p.peek() == Some(&Tok::Dot) {
            p.pos += 1;
        } else {
            break;
        }
    }
    if parts.len() > 3 {
        let full: Vec<&str> = parts.iter().map(|x| x.0.as_str()).collect();
        let message = format!("improper qualified name (too many dotted names): {}", full.join("."));
        return Err(PgError::new(SqlState::SYNTAX_ERROR, message));
    }
    if parts.len() > 2 {
        let full: Vec<&str> = parts.iter().map(|x| x.0.as_str()).collect();
        if parts.len() > 3 {
            return Err(PgError::new(
                SqlState::SYNTAX_ERROR,
                format!("improper qualified name (too many dotted names): {}", full.join(".")),
            ));
        }
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cross-database references are not implemented: {}", full.join(".")),
        ));
    }
    let mut tn = TypeName::default();
    let Some((last, last_q)) = parts.pop() else { return Err(p.err_here()) };
    tn.quoted = last_q;
    tn.name = last;
    if let Some((sch, _)) = parts.pop() {
        tn.schema = Some(sch);
    }
    let keyword = tn.schema.is_none() && !tn.quoted;
    let mut mods_done = false;
    if keyword {
        let first = tn.name.clone();
        match first.as_str() {
            "double" => {
                p.expect_word("precision")?;
                tn.name = "double precision".into();
            }
            "character" | "char" | "nchar" | "national" => {
                if first == "national" && !(p.eat_word("character") || p.eat_word("char")) {
                    return Err(p.err_here());
                }
                tn.name = "character".into();
                if p.eat_word("varying") {
                    tn.name = "character varying".into();
                }
            }
            "bit" => {
                if p.eat_word("varying") {
                    tn.name = "bit varying".into();
                }
            }
            "interval" => {
                if let Some(a) = p.interval_field() {
                    p.pos += 1;
                    let mut b = a;
                    if p.eat_word("to") {
                        b = match p.interval_field() {
                            Some(b) => b,
                            None => return Err(p.err_here()),
                        };
                        p.pos += 1;
                    }
                    let legal = match a {
                        0 => b == 0 || b == 1,
                        1 => b == 1,
                        _ => b >= a,
                    };
                    if !legal {
                        return Err(syntax_err("syntax error at or near \"to\""));
                    }
                    let bits = [ivf::YEAR, ivf::MONTH, ivf::DAY, ivf::HOUR, ivf::MINUTE, ivf::SECOND];
                    let mut range = 0;
                    if a == 0 && b == 1 {
                        range = ivf::YEAR | ivf::MONTH;
                    } else {
                        for bit in &bits[a..=b] {
                            range |= *bit;
                        }
                    }
                    tn.interval_range = Some(range);
                    let m = p.mods_opt()?;
                    if !m.is_empty() && b != 5 {
                        return Err(syntax_err("syntax error at or near \"(\""));
                    }
                    tn.typmods = m;
                    mods_done = true;
                }
            }
            _ => {}
        }
    }
    if !mods_done {
        if keyword && INT_TYPMOD_ONLY_NAMES.contains(&tn.name.as_str()) {
            tn.typmods = p.mods_opt()?;
        } else {
            (tn.typmods, tn.deferred_typmod) = p.mods_generic()?;
        }
    }
    if keyword && (tn.name == "time" || tn.name == "timestamp") {
        if p.eat_word("with") {
            p.expect_word("time")?;
            p.expect_word("zone")?;
            tn.name.push_str(" with time zone");
        } else if p.eat_word("without") {
            p.expect_word("time")?;
            p.expect_word("zone")?;
            tn.name.push_str(" without time zone");
        }
    }
    loop {
        if p.peek() == Some(&Tok::LBracket) {
            p.bracket_suffix()?;
            tn.array_dims += 1;
        } else if p.eat_word("array") {
            if p.peek() == Some(&Tok::LBracket) {
                p.bracket_suffix()?;
            }
            tn.array_dims += 1;
        } else {
            break;
        }
    }
    if p.pos != p.toks.len() {
        return Err(p.err_here());
    }
    Ok(tn)
}

/// Parse a type name from text (regtype input, `to_regtype`, `format('%s'::regtype)`):
/// e.g. `"character varying(10)[]"`, `"timestamp(3) with time zone"`, `"public.mood"`, `"\"char\""`.
// CONTRACT
pub fn parse_type_string(env: &dyn TypeEnv, s: &str) -> Result<TypeId> {
    if is_no_type_string(s) {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("invalid type name \"{s}\"")));
    }
    // PG reports a syntax error in the type string with the string as context, at its offset inside the
    // string when the call is made while the statement runs.
    let tn = parse_type_name(s).map_err(|e| {
        if e.sqlstate == SqlState::SYNTAX_ERROR && !e.message.starts_with("improper qualified name") {
            e.with_context_line(format!("invalid type name \"{s}\""))
        } else {
            e
        }
    })?;
    resolve_type_name(env, &tn)
}

/// A string the grammar reads but that names no type: blank, or a `SETOF` type. PostgreSQL reports it
/// softly, so `to_regtype` returns NULL for it.
pub(crate) fn is_no_type_string(s: &str) -> bool {
    let s = s.trim();
    s.is_empty()
        || s.split_once(char::is_whitespace)
            .is_some_and(|(first, rest)| first.eq_ignore_ascii_case("setof") && parse_type_name(rest).is_ok())
}

// ---------------------------------------------------------------------------------------------
// format_type
// ---------------------------------------------------------------------------------------------

fn quote_ident(s: &str) -> String {
    match quote_identifier(s) {
        Ok(q) => q,
        Err(_) => {
            let mut chars = s.chars();
            let ok = match chars.next() {
                Some(c) => {
                    (c.is_ascii_lowercase() || c == '_')
                        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$')
                }
                None => false,
            };
            if ok {
                s.to_string()
            } else {
                format!("\"{}\"", s.replace('"', "\"\""))
            }
        }
    }
}

/// PG `printTypmod`: base name plus the type's typmodout text.
fn print_typmod(base: &str, oid: Oid, typmod_v: i32) -> Result<String> {
    let mut suffix = typmod::typmod_out(oid, typmod_v)?;
    let tz = match oid {
        oids::TIME | oids::TIMESTAMP => Some(" without time zone"),
        oids::TIMETZ | oids::TIMESTAMPTZ => Some(" with time zone"),
        _ => None,
    };
    if let Some(tz) = tz
        && !suffix.contains("time zone") {
            suffix.push_str(tz);
        }
    Ok(format!("{base}{suffix}"))
}

/// `typmod_given` mirrors FORMAT_TYPE_TYPEMOD_GIVEN (false for `format_type_be`).
fn format_base(env: &dyn TypeEnv, info: &registry::TypeInfo, typmod_v: i32, typmod_given: bool) -> Result<String> {
    let with_typemod = typmod_given && typmod_v >= 0;
    let oid = info.oid;
    let plain = |given_name: &str, plain_name: &str| -> Result<String> {
        if with_typemod {
            print_typmod(given_name, oid, typmod_v)
        } else {
            Ok(plain_name.to_string())
        }
    };
    Ok(match oid {
        oids::BIT => {
            if with_typemod {
                print_typmod("bit", oid, typmod_v)?
            } else if typmod_given {
                // bit with typmod -1 is not BIT (= BIT(1)); the quoted name avoids a bogus typmod.
                "\"bit\"".to_string()
            } else {
                "bit".to_string()
            }
        }
        oids::BOOL => "boolean".to_string(),
        oids::BPCHAR => {
            if with_typemod {
                print_typmod("character", oid, typmod_v)?
            } else if typmod_given {
                "bpchar".to_string()
            } else {
                "character".to_string()
            }
        }
        oids::FLOAT4 => "real".to_string(),
        oids::FLOAT8 => "double precision".to_string(),
        oids::INT2 => "smallint".to_string(),
        oids::INT4 => "integer".to_string(),
        oids::INT8 => "bigint".to_string(),
        oids::NUMERIC => plain("numeric", "numeric")?,
        oids::INTERVAL => plain("interval", "interval")?,
        oids::TIME => plain("time", "time without time zone")?,
        oids::TIMETZ => plain("time", "time with time zone")?,
        oids::TIMESTAMP => plain("timestamp", "timestamp without time zone")?,
        oids::TIMESTAMPTZ => plain("timestamp", "timestamp with time zone")?,
        oids::VARBIT => plain("bit varying", "bit varying")?,
        oids::VARCHAR => plain("character varying", "character varying")?,
        oids::CHAR => "\"char\"".to_string(),
        // format_type.c special-cases JSONOID: the name is never quoted although JSON is a keyword.
        oids::JSON => "json".to_string(),
        _ => {
            let name: &str = &info.name;
            let written = if env.type_by_name(None, name) == Some(oid) {
                quote_ident(name)
            } else {
                let nsp = if info.namespace == oids::PG_CATALOG_NAMESPACE {
                    Some("pg_catalog".to_string())
                } else {
                    env.reg_name(RegKind::Namespace, info.namespace)
                };
                match nsp {
                    Some(n) => format!("{}.{}", n, quote_ident(name)),
                    None => quote_ident(name),
                }
            };
            // A user type that took over another type's modifier functions prints modifiers as it does.
            let like = env.typmod_like(oid);
            if with_typemod && crate::contrib::vector::is_vector_input(info.input) {
                format!("{written}{}", crate::contrib::vector::vector_typmod_out(typmod_v))
            } else if with_typemod && like != oid {
                print_typmod(&written, like, typmod_v)?
            } else {
                written
            }
        }
    })
}

fn format_type_impl(env: &dyn TypeEnv, oid: Oid, typmod_v: i32, typmod_given: bool) -> Result<String> {
    if oid == 0 {
        return Ok("-".to_string());
    }
    let info = match env.type_info(oid) {
        Some(i) => i,
        None => return Ok("???".to_string()),
    };
    if info.is_array() && info.storage != b'p' {
        let elem = match env.type_info(info.elem) {
            Some(e) => e,
            None => return Ok("???".to_string()),
        };
        let mut s = format_base(env, &elem, typmod_v, typmod_given)?;
        s.push_str("[]");
        return Ok(s);
    }
    format_base(env, &info, typmod_v, typmod_given)
}

/// PG `format_type` (see module docs for exact outputs). typmod < 0 = none.
// CONTRACT
pub fn format_type(env: &dyn TypeEnv, oid: Oid, typmod: i32) -> Result<String> {
    format_type_impl(env, oid, typmod, true)
}

/// PG `format_type_be_qualified` (FORMAT_TYPE_FORCE_QUALIFY, used by object identities such as a cast's):
/// a type with a keyword name keeps it (`integer`, `double precision`); any other type is schema-qualified
/// even when it is visible (`pg_catalog.date`, `pg_catalog.date[]`).
pub fn format_type_be_qualified(env: &dyn TypeEnv, oid: Oid) -> Result<String> {
    let Some(info) = env.type_info(oid) else { return format_type(env, oid, -1) };
    if info.is_array() && info.storage != b'p' {
        return Ok(format!("{}[]", format_type_be_qualified(env, info.elem)?));
    }
    let keyword = matches!(
        oid,
        oids::BIT
            | oids::BOOL
            | oids::BPCHAR
            | oids::FLOAT4
            | oids::FLOAT8
            | oids::INT2
            | oids::INT4
            | oids::INT8
            | oids::NUMERIC
            | oids::INTERVAL
            | oids::TIME
            | oids::TIMETZ
            | oids::TIMESTAMP
            | oids::TIMESTAMPTZ
            | oids::VARBIT
            | oids::VARCHAR
            | oids::CHAR
            | oids::JSON
    );
    if keyword {
        return format_base(env, &info, -1, false);
    }
    let nsp = if info.namespace == oids::PG_CATALOG_NAMESPACE {
        Some("pg_catalog".to_string())
    } else {
        env.reg_name(RegKind::Namespace, info.namespace)
    };
    Ok(match nsp {
        Some(n) => format!("{}.{}", n, quote_ident(&info.name)),
        None => quote_ident(&info.name),
    })
}

/// Short display name used inside error messages for builtin types (PG uses `format_type_be`, i.e.
/// `format_type` without typmod): `integer`, `text`, `double precision`, `timestamp with time zone`.
pub fn display_name(env: &dyn TypeEnv, oid: Oid) -> String {
    format_type_impl(env, oid, -1, false).unwrap_or_else(|_| {
        env.type_info(oid).map(|t| t.name.into_owned()).unwrap_or_else(|| oid.to_string())
    })
}

