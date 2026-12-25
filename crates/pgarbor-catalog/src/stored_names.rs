//! Name resolution for re-binding STORED query and expression text.
//!
//! PostgreSQL stores parsed trees, so a stored query keeps the identity of every object it names.
//! PGArbor stores canonical text: names that were visible when it was written are unqualified. In a
//! stored-text env an unqualified name therefore resolves only to `pg_catalog` or to an object in the
//! expression's recorded dependencies, never through the current search_path. A name that cannot be
//! tied to exactly one of those fails, so a changed binding is never used silently.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pgarbor_common::{Oid, PgError, Result, SqlState};

use crate::env::CatalogEnv;
use crate::snapshot::UserTypeRef;
use crate::model::{ObjClass, ObjectAddress, RelKind, RelShape, StoredCast, StoredExpr};

#[derive(Clone, Debug)]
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

/// The stored expressions being re-bound, innermost last. A clone starts from a copy, so an env never
/// sees the frames entered on another one.
#[derive(Debug, Default)]
pub(crate) struct NameFrames(Frames);

impl NameFrames {
    pub(crate) fn active(&self) -> bool {
        !lock(&self.0).is_empty()
    }
}

impl Clone for NameFrames {
    fn clone(&self) -> NameFrames {
        let frames = lock(&self.0).clone();
        NameFrames(Arc::new(Mutex::new(frames)))
    }
}

type Frames = Arc<Mutex<Vec<Frame>>>;

fn lock(frames: &Frames) -> MutexGuard<'_, Vec<Frame>> {
    frames.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Restores the enclosing stored expression's names when dropped.
#[must_use]
pub struct StoredScope(Frames);

impl Drop for StoredScope {
    fn drop(&mut self) {
        lock(&self.0).pop();
    }
}

/// The recorded casts and XML name lists of one stored expression.
type CastFrame = (Vec<StoredCast>, Vec<Vec<String>>, Vec<RelShape>, Vec<String>);

/// Conversions and XML names of the stored expressions being re-bound. A clone starts from a copy, so an env never
/// sees the frames of another one.
#[derive(Debug, Default)]
pub(crate) struct CastFrames(Mutex<Vec<CastFrame>>);

impl CastFrames {
    fn lock(&self) -> MutexGuard<'_, Vec<CastFrame>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The conversion the innermost stored expression recorded for this pair.
    pub(crate) fn find(&self, source: Oid, target: Oid) -> Option<StoredCast> {
        self.lock().last()?.0.iter().find(|c| c.source == source && c.target == target).copied()
    }
}

impl Clone for CastFrames {
    fn clone(&self) -> CastFrames {
        CastFrames(Mutex::new(self.lock().clone()))
    }
}

/// Restores the enclosing expression's conversions when dropped.
#[must_use]
pub struct StoredCastScope<'e>(&'e CastFrames);

impl Drop for StoredCastScope<'_> {
    fn drop(&mut self) {
        self.0.lock().pop();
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
    TsConfig,
    TsDict,
}

#[derive(Debug, PartialEq)]
enum Token {
    /// Identifier or keyword; `quoted` ones are never keywords.
    Word { text: String, quoted: bool },
    /// A string constant, with its contents as written.
    Literal(String),
    /// `.`, `(`, `)`, `,`, `::` or an operator.
    Symbol(String),
}

/// The tokens of stored SQL text, without comments. A string constant is one token, so names inside
/// it only count where it is a `regclass` argument.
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
            let start = i;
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
            out.push(Token::Literal(c[start..i.min(c.len())].iter().collect()));
            i += 1;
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

/// Whether a constant cast to `reg_type` (`regclass`, or an argument of a sequence function) spells
/// `schema.name`.
fn reg_literal(t: &[Token], reg_type: &str, schema: &str, name: &str) -> bool {
    let word = |token: Option<&Token>, want: &str| matches!(token, Some(Token::Word { text, .. }) if text == want);
    let symbol = |token: Option<&Token>, want: &str| matches!(token, Some(Token::Symbol(s)) if s == want);
    t.iter().enumerate().any(|(i, token)| {
        let Token::Literal(body) = token else { return false };
        let parts = tokens(body);
        let spelled = parts.len() == 3 && word(parts.first(), schema) && symbol(parts.get(1), ".") && word(parts.get(2), name);
        let argument = reg_type == "regclass"
            && i >= 2
            && symbol(t.get(i - 1), "(")
            && ["nextval", "currval", "setval"].iter().any(|f| word(t.get(i - 2), f));
        let cast = symbol(t.get(i + 1), "::")
            && (word(t.get(i + 2), reg_type) || word(t.get(i + 4), reg_type));
        spelled && (argument || cast)
    })
}

/// Where in a statement a token stands, for telling a relation name from a column reference `a.b`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Other,
    /// Right after `FROM`, `JOIN`, `USING`, a FROM-list comma or a parenthesis of a join: a relation, or
    /// a function when `(` follows its name.
    FromItem,
    /// Right after `INSERT INTO`, `MERGE INTO` or `UPDATE`: a relation, whose column list may follow.
    Target,
}

/// The place of each token of a query, a DML statement or a `BEGIN ATOMIC` body.
fn places(t: &[Token]) -> Vec<Place> {
    // Per parenthesis level: (is a statement that can have a FROM clause, inside that clause).
    let mut levels = vec![(false, false)];
    let mut out = vec![Place::Other; t.len()];
    let mut place = Place::Other;
    for (i, token) in t.iter().enumerate() {
        out[i] = place;
        let level = levels.len() - 1;
        let previous = i.checked_sub(1).and_then(|p| t.get(p));
        let mut opens = Place::Other;
        match token {
            Token::Word { text, quoted: false } => match text.as_str() {
                "select" | "delete" => levels[level] = (true, false),
                // Not `extract(epoch FROM x)` or `IS DISTINCT FROM x`.
                "from" if levels[level].0 && !matches!(previous, Some(Token::Word { text, .. }) if text == "distinct") => {
                    levels[level].1 = true;
                    opens = Place::FromItem;
                }
                "into" => {
                    levels[level] = (true, true);
                    opens = Place::Target;
                }
                // The statement, not `DO UPDATE`, `THEN UPDATE`, `FOR UPDATE` or a column of that name.
                "update" if starts_statement(previous) && matches!(t.get(i + 1), Some(Token::Word { .. })) => {
                    levels[level] = (true, true);
                    opens = Place::Target;
                }
                // The other relations of DELETE and MERGE; a join's USING has a column list.
                "using" if levels[level].1 => opens = Place::FromItem,
                // A join can follow an earlier join's ON clause.
                "join" if levels[level].0 => {
                    levels[level].1 = true;
                    opens = Place::FromItem;
                }
                "only" | "lateral" => opens = place,
                "set" | "values" | "returning" | "where" | "group" | "having" | "window" | "order" | "limit" | "offset" | "union"
                | "intersect" | "except" => levels[level].1 = false,
                _ => {}
            },
            Token::Symbol(sym) if sym == "," && levels[level].1 => opens = Place::FromItem,
            Token::Symbol(sym) if sym == ";" => levels[level] = (false, false),
            Token::Symbol(sym) if sym == "(" => {
                let join = place == Place::FromItem;
                levels.push((join, join));
                opens = place;
            }
            Token::Symbol(sym) if sym == ")" && level > 0 => {
                levels.pop();
            }
            _ => {}
        }
        place = opens;
    }
    out
}

/// Whether a statement can begin after `previous`.
fn starts_statement(previous: Option<&Token>) -> bool {
    match previous {
        None => true,
        Some(Token::Word { text, quoted: false }) => text == "atomic",
        Some(Token::Symbol(s)) => matches!(s.as_str(), ";" | "(" | ")"),
        Some(_) => false,
    }
}

/// `sql` writes `schema.name` where an object of this kind is named.
fn written_qualified(sql: &str, schema: &str, name: &str, kind: NameUse) -> bool {
    let t = tokens(sql);
    let word = |i: usize, want: &str| matches!(t.get(i), Some(Token::Word { text, .. }) if text == want);
    let symbol = |i: usize, want: &str| matches!(t.get(i), Some(Token::Symbol(s)) if s == want);
    let keyword = |i: usize, want: &str| matches!(t.get(i), Some(Token::Word { text, quoted: false }) if text == want);
    let place = places(&t);
    match kind {
        NameUse::Relation if reg_literal(&t, "regclass", schema, name) => return true,
        NameUse::TsConfig => return reg_literal(&t, "regconfig", schema, name),
        NameUse::TsDict => return reg_literal(&t, "regdictionary", schema, name),
        _ => {}
    }
    (0..t.len()).any(|i| {
        let spelled = word(i, schema) && symbol(i + 1, ".") && (word(i + 2, name) || symbol(i + 2, name));
        if !spelled {
            return false;
        }
        let before = |want: &str| i > 0 && (keyword(i - 1, want) || symbol(i - 1, want));
        match kind {
            NameUse::Function => place[i] != Place::Target && symbol(i + 3, "("),
            NameUse::Relation => match place[i] {
                Place::Target => true,
                Place::FromItem => !symbol(i + 3, "("),
                Place::Other => false,
            },
            NameUse::Type => before("::") || before("as") || matches!(t.get(i + 3), Some(Token::Literal(_))),
            NameUse::Operator => i >= 2 && keyword(i - 2, "operator") && symbol(i - 1, "("),
            NameUse::Collation => before("collate"),
            // Only ever written as a constant.
            NameUse::TsConfig | NameUse::TsDict => false,
        }
    })
}

impl CatalogEnv {
    /// The same env resolving names as the stored text `sql` wrote them ([`CatalogEnv::enter_stored`]),
    /// for as long as it lives.
    pub fn for_stored_text(&self, sql: &str, deps: &[ObjectAddress]) -> CatalogEnv {
        let env = self.clone();
        lock(&env.stored.0).push(Frame { sql: sql.to_string(), deps: deps.to_vec() });
        env
    }

    /// Until the result is dropped, names resolve as the stored text `sql` with recorded dependencies
    /// `deps` wrote them, not through the search_path. Only stored text may be bound meanwhile.
    pub fn enter_stored(&self, sql: &str, deps: &[ObjectAddress]) -> StoredScope {
        lock(&self.stored.0).push(Frame { sql: sql.to_string(), deps: deps.to_vec() });
        StoredScope(self.stored.0.clone())
    }

    /// Until the result is dropped, the conversions a stored expression recorded (`StoredExpr::casts`)
    /// take the place of the `pg_cast` rows for the same types, and its `xml_names` are in force.
    pub fn enter_stored_casts(&self, stored: &StoredExpr) -> StoredCastScope<'_> {
        self.stored_casts.lock().push((stored.casts.clone(), stored.xml_names.clone(), stored.shapes.clone(), stored.generated_aliases.clone()));
        StoredCastScope(&self.stored_casts)
    }

    /// Whether the printer made up `alias` in the innermost stored text being re-bound.
    pub fn stored_alias_is_generated(&self, alias: &str) -> bool {
        self.stored_casts.lock().last().is_some_and(|f| f.3.iter().any(|a| a == alias))
    }

    /// The alias that was written where the printer had to print `shown` in the innermost stored text.
    pub fn stored_written_alias(&self, shown: &str) -> Option<String> {
        let frames = self.stored_casts.lock();
        let written = frames.last()?.3.iter().find_map(|a| a.strip_prefix(shown)?.strip_prefix('\u{1}'));
        written.map(str::to_string)
    }

    /// The columns `rel` had when the innermost stored text being re-bound was written.
    pub fn stored_shape(&self, rel: Oid) -> Option<RelShape> {
        self.stored_casts.lock().last()?.2.iter().find(|s| s.rel == rel).cloned()
    }

    /// `StoredExpr::shapes` for a text that depends on `deps`: the relations it names, and the composite
    /// types it reads rows of.
    pub fn shapes_of(&self, deps: &[ObjectAddress]) -> Vec<RelShape> {
        let snapshot = self.snapshot();
        let row_type = |oid: Oid| match snapshot.user_type(oid) {
            Some(UserTypeRef::RowType(relid)) => Some(relid),
            _ => None,
        };
        let mut out: Vec<RelShape> = Vec::new();
        for dep in deps {
            let relid = match dep.class {
                ObjClass::Relation => Some(dep.oid),
                ObjClass::Type => row_type(dep.oid),
                ObjClass::Proc => snapshot.function(dep.oid).and_then(|f| row_type(f.ret)),
                _ => None,
            };
            match relid {
                Some(rel) if !out.iter().any(|s| s.rel == rel) => out.extend(self.shape_now(rel)),
                _ => {}
            }
        }
        out
    }

    /// The shapes to record for a text printed again for this catalog: it names (in its column alias
    /// lists) every column a relation has now. A composite type keeps its width, because the alias list of
    /// a function does not take the attributes the type gained.
    pub fn shapes_of_reprinted(&self, recorded: &[RelShape]) -> Vec<RelShape> {
        recorded
            .iter()
            .map(|old| {
                let composite = self.snapshot().relation(old.rel).is_some_and(|r| r.kind == RelKind::CompositeType);
                match self.shape_now(old.rel) {
                    Some(now) if composite => RelShape { natts: old.natts, lost: old.lost.clone(), ..now },
                    Some(now) => {
                        let function_natts = Some(old.function_natts.unwrap_or(old.natts));
                        RelShape { function_natts, lost: old.lost.clone(), ..now }
                    }
                    None => old.clone(),
                }
            })
            .collect()
    }

    fn shape_now(&self, rel: Oid) -> Option<RelShape> {
        let rel = self.snapshot().relation(rel)?;
        Some(RelShape {
            rel: rel.oid,
            natts: rel.columns.iter().map(|c| c.attnum).max().unwrap_or(0),
            dropped: rel.columns.iter().filter(|c| c.dropped).map(|c| c.attnum).collect(),
            function_natts: None,
            lost: Vec::new(),
        })
    }

    /// `StoredExpr::xml_names` of the innermost stored expression being re-bound.
    pub fn stored_xml_names(&self) -> Vec<Vec<String>> {
        self.stored_casts.lock().last().map(|f| f.1.clone()).unwrap_or_default()
    }
    /// Recorded dependencies of `class` in the innermost stored expression.
    pub(crate) fn stored_deps(&self, class: ObjClass) -> Option<Vec<Oid>> {
        let frames = lock(&self.stored.0);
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
        let sql = lock(&self.stored.0).last().map(|f| f.sql.clone()).unwrap_or_default();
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
        // A whole row prints its relation's row type, or the composite a function it calls returns.
        for relid in self.stored_deps(ObjClass::Relation).unwrap_or_default() {
            deps.extend(self.snapshot().relation(relid).map(|r| r.rowtype).filter(|t| *t != 0));
        }
        for proc in self.stored_deps(ObjClass::Proc).unwrap_or_default() {
            deps.extend(self.snapshot().function(proc).map(|f| f.ret));
        }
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
        let relation = |sql| written_qualified(sql, "second", "f", NameUse::Relation);
        assert!(relation("SELECT 1 FROM t, second.f"));
        assert!(relation("SELECT 1 FROM (second.f JOIN t ON true)"));
        assert!(relation("SELECT 1 FROM t JOIN u ON true JOIN second.f ON true"));
        assert!(relation("SELECT 1 FROM t JOIN u ON t.a IN (1, 2), second.f"));
        assert!(relation("SELECT (SELECT 1 FROM second.f) FROM t"));
        assert!(!relation("SELECT a, second.f, g(second.f), (second.f) FROM t second"));
        assert!(!relation("SELECT 1 FROM t second WHERE (second.f) IN (1, second.f)"));
        assert!(!relation("SELECT extract(epoch FROM second.f) FROM t second"));
        assert!(!relation("SELECT 1 FROM t second WHERE 1 IS DISTINCT FROM second.f"));
        assert!(relation("BEGIN ATOMIC\n INSERT INTO second.f (a)  SELECT f_1.a FROM f f_1;\nEND"));
        assert!(!call("INSERT INTO second.f (a) VALUES (f(1))"));
        assert!(relation("BEGIN ATOMIC\n SELECT 1;\n UPDATE second.f SET a = 1 FROM f x;\nEND"));
        assert!(relation("UPDATE ONLY second.f SET a = 1"));
        assert!(relation("UPDATE f SET a = 1, b = 2 FROM t, second.f"));
        assert!(relation("DELETE FROM f USING second.f WHERE true"));
        assert!(relation("MERGE INTO f USING second.f ON true WHEN MATCHED THEN DELETE"));
        assert!(relation("WITH x AS (UPDATE second.f SET a = 1 RETURNING a) SELECT 1 FROM x"));
        assert!(!relation("UPDATE t second SET a = 1, b = second.f, c = (second.f)"));
        assert!(!relation("INSERT INTO t second (a, b) VALUES (1, second.f) RETURNING a, second.f"));
        assert!(!relation("MERGE INTO t second USING u ON true WHEN MATCHED THEN UPDATE SET a = 1, b = second.f"));
        assert!(!relation("SELECT update, second.f FROM t second JOIN u USING (a, b) ORDER BY 1, second.f"));
        assert!(relation("SELECT nextval('second.f'), nextval('f')"));
        assert!(relation("SELECT nextval('second.f'::regclass)"));
        assert!(relation("SELECT 'second.f'::pg_catalog.regclass"));
        assert!(written_qualified("to_tsvector('second.f'::regconfig, b)", "second", "f", NameUse::TsConfig));
        assert!(!written_qualified("to_tsvector('second.f'::regconfig, b)", "second", "f", NameUse::TsDict));
        assert!(written_qualified("SELECT 'a'::second.f", "second", "f", NameUse::Type));
        assert!(written_qualified("SELECT a OPERATOR(second.@@) b", "second", "@@", NameUse::Operator));
        assert!(written_qualified("SELECT (a COLLATE second.f)", "second", "f", NameUse::Collation));
    }
}
