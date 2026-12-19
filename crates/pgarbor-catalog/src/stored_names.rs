//! Name resolution for re-binding STORED query text (materialized view refresh).
//!
//! PostgreSQL stores parsed trees, so a stored query keeps the identity of every object it names.
//! PGArbor stores canonical text: names that were visible when it was written are unqualified. In a
//! stored-text env an unqualified name therefore resolves only to `pg_catalog` or to an object in the
//! expression's recorded dependencies, never through the current search_path. A name that cannot be
//! tied to exactly one of those fails, so a changed binding is never used silently.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pgarbor_common::{Oid, PgError, Result, SqlState};

use crate::env::CatalogEnv;
use crate::model::{ObjClass, ObjectAddress};

#[derive(Debug)]
pub(crate) struct Frame {
    sql: String,
    deps: Vec<ObjectAddress>,
}

/// 55000 for an unqualified name that two recorded objects could be.
pub(crate) fn ambiguous(name: &str) -> PgError {
    PgError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("cannot tell which \"{name}\" the stored definition refers to"),
    )
    .with_hint("Drop and re-create the object that holds this definition.")
}

pub(crate) type Frames = Arc<Mutex<Vec<Frame>>>;

fn lock(frames: &Frames) -> MutexGuard<'_, Vec<Frame>> {
    frames.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn frames(sql: &str, deps: &[ObjectAddress]) -> Frames {
    Arc::new(Mutex::new(vec![Frame { sql: sql.to_string(), deps: deps.to_vec() }]))
}

/// Restores the enclosing stored expression's names when dropped.
#[must_use]
pub struct StoredScope(Frames);

impl Drop for StoredScope {
    fn drop(&mut self) {
        lock(&self.0).pop();
    }
}

/// What an unqualified name stands for, which decides where its qualified spelling can occur.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NameUse {
    Relation,
    Type,
    Function,
    Operator,
    Collation,
}

#[derive(Debug, PartialEq)]
enum Token {
    /// Identifier or keyword; `quoted` ones are never keywords.
    Word { text: String, quoted: bool },
    Literal,
    /// `.`, `(`, `)`, `,`, `::` or an operator.
    Symbol(String),
}

/// The tokens of stored SQL text, without comments. String contents are dropped, so names inside
/// literals never count.
fn tokens(sql: &str) -> Vec<Token> {
    const OPERATOR_CHARS: &str = "+-*/<>=~!@#%^&|`?";
    let c: Vec<char> = sql.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '-' && at(i + 1) == '-' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && at(i + 1) == '*' {
            i += 2;
            while i < c.len() && !(c[i] == '*' && at(i + 1) == '/') {
                i += 1;
            }
            i += 2;
        } else if ch == '\'' {
            let escapes = matches!(out.last(), Some(Token::Word { text, quoted: false }) if text == "e");
            if escapes {
                out.pop();
            }
            i += 1;
            while i < c.len() {
                if escapes && c[i] == '\\' {
                    i += 2;
                } else if c[i] == '\'' && at(i + 1) == '\'' {
                    i += 2;
                } else if c[i] == '\'' {
                    break;
                } else {
                    i += 1;
                }
            }
            i += 1;
            out.push(Token::Literal);
        } else if ch == '"' {
            let mut text = String::new();
            i += 1;
            while i < c.len() && !(c[i] == '"' && at(i + 1) != '"') {
                if c[i] == '"' {
                    i += 1;
                }
                text.push(c[i]);
                i += 1;
            }
            i += 1;
            out.push(Token::Word { text, quoted: true });
        } else if ch.is_alphanumeric() || ch == '_' {
            let start = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$') {
                i += 1;
            }
            out.push(Token::Word { text: c[start..i].iter().collect::<String>().to_lowercase(), quoted: false });
        } else if ch == ':' && at(i + 1) == ':' {
            out.push(Token::Symbol("::".to_string()));
            i += 2;
        } else if OPERATOR_CHARS.contains(ch) {
            let start = i;
            while i < c.len() && OPERATOR_CHARS.contains(c[i]) {
                i += 1;
            }
            out.push(Token::Symbol(c[start..i].iter().collect()));
        } else {
            out.push(Token::Symbol(ch.to_string()));
            i += 1;
        }
    }
    out
}

/// `sql` writes `schema.name` where an object of this kind is named.
fn written_qualified(sql: &str, schema: &str, name: &str, kind: NameUse) -> bool {
    let t = tokens(sql);
    let word = |i: usize, want: &str| matches!(t.get(i), Some(Token::Word { text, .. }) if text == want);
    let symbol = |i: usize, want: &str| matches!(t.get(i), Some(Token::Symbol(s)) if s == want);
    let keyword = |i: usize, want: &str| matches!(t.get(i), Some(Token::Word { text, quoted: false }) if text == want);
    (0..t.len()).any(|i| {
        let spelled = word(i, schema) && symbol(i + 1, ".") && (word(i + 2, name) || symbol(i + 2, name));
        if !spelled {
            return false;
        }
        let before = |want: &str| i > 0 && (keyword(i - 1, want) || symbol(i - 1, want));
        match kind {
            NameUse::Function => symbol(i + 3, "("),
            NameUse::Relation => ["from", "join", "only", ",", "("].iter().any(|w| before(w)) && !symbol(i + 3, "("),
            NameUse::Type => before("::") || before("as") || matches!(t.get(i + 3), Some(Token::Literal)),
            NameUse::Operator => i >= 2 && keyword(i - 2, "operator") && symbol(i - 1, "("),
            NameUse::Collation => before("collate"),
        }
    })
}

impl CatalogEnv {
    /// Enter a nested stored expression (a view or policy inside a stored query). No effect unless
    /// this env already resolves stored names.
    pub fn enter_stored(&self, sql: &str, deps: &[ObjectAddress]) -> Option<StoredScope> {
        let frames = self.stored.as_ref()?;
        lock(frames).push(Frame { sql: sql.to_string(), deps: deps.to_vec() });
        Some(StoredScope(frames.clone()))
    }

    /// Recorded dependencies of `class` in the innermost stored expression.
    pub(crate) fn stored_deps(&self, class: ObjClass) -> Option<Vec<Oid>> {
        let frames = lock(self.stored.as_ref()?);
        let frame = frames.last()?;
        let mut out: Vec<Oid> = Vec::new();
        for dep in frame.deps.iter().filter(|d| d.class == class) {
            if !out.contains(&dep.oid) {
                out.push(dep.oid);
            }
        }
        Some(out)
    }

    /// The candidates an unqualified `name` can mean: stored text is canonical, so an object it
    /// writes schema-qualified anywhere was not visible and the unqualified name is not it.
    pub(crate) fn unqualified_candidates(&self, name: &str, mut found: Vec<(Oid, Oid)>, kind: NameUse) -> Vec<Oid> {
        let sql = self.stored.as_ref().and_then(|f| lock(f).last().map(|f| f.sql.clone())).unwrap_or_default();
        found.retain(|(_, ns)| {
            let schema = self.snapshot().namespace(*ns).map(|n| n.name.as_str()).unwrap_or("");
            !written_qualified(&sql, schema, name, kind)
        });
        found.into_iter().map(|(oid, _)| oid).collect()
    }

    /// The single object an unqualified `name` means among `(oid, namespace)` candidates.
    pub(crate) fn unique_stored(&self, name: &str, found: Vec<(Oid, Oid)>, kind: NameUse) -> Result<Option<Oid>> {
        let left = self.unqualified_candidates(name, found, kind);
        match left.as_slice() {
            [] => Ok(None),
            [oid] => Ok(Some(*oid)),
            _ => Err(ambiguous(name)),
        }
    }

    /// Relation or sequence named `name` among the recorded dependencies.
    pub(crate) fn stored_class(&self, name: &str) -> Result<Option<Oid>> {
        let Some(deps) = self.stored_deps(ObjClass::Relation) else { return Ok(None) };
        let found = deps
            .into_iter()
            .filter_map(|oid| self.snapshot().class_identity(oid).filter(|c| c.1 == name).map(|c| (oid, c.0)))
            .collect();
        self.unique_stored(name, found, NameUse::Relation)
    }

    /// User type named `name` among the recorded dependencies (or the element of a recorded array).
    pub(crate) fn stored_type(&self, name: &str) -> Result<Option<Oid>> {
        let Some(mut deps) = self.stored_deps(ObjClass::Type) else { return Ok(None) };
        let elements: Vec<Oid> = deps
            .iter()
            .filter_map(|oid| pgarbor_types::registry::element_type_of(self, *oid))
            .filter(|oid| *oid != 0)
            .collect();
        deps.extend(elements);
        let mut found: Vec<(Oid, Oid)> = Vec::new();
        for oid in deps {
            if let Some((ns, type_name)) = self.type_identity(oid) {
                if type_name == name && !found.contains(&(oid, ns)) {
                    found.push((oid, ns));
                }
            }
        }
        self.unique_stored(name, found, NameUse::Type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_names_are_matched_as_tokens_in_their_position() {
        let call = |sql| written_qualified(sql, "second", "f", NameUse::Function);
        assert!(call("SELECT second.f(1)"));
        assert!(call("SELECT \"second\" . f (1)"));
        assert!(!call("SELECT 'second.f(1)', f(1) -- second.f(1)\n"));
        assert!(!call("SELECT second.f, f(1) FROM t second /* second.f( */"));
        assert!(written_qualified("SELECT 1 FROM second.f", "second", "f", NameUse::Relation));
        assert!(!written_qualified("SELECT x + second.f FROM t second", "second", "f", NameUse::Relation));
        assert!(written_qualified("SELECT 'a'::second.f", "second", "f", NameUse::Type));
        assert!(written_qualified("SELECT a OPERATOR(second.@@) b", "second", "@@", NameUse::Operator));
        assert!(written_qualified("SELECT (a COLLATE second.f)", "second", "f", NameUse::Collation));
    }
}
