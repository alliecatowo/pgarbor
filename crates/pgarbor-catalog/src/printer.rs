//! Printing stored definitions for the session that asks (amendment pgarbor-catalog-definition-printer).
//!
//! PostgreSQL stores parsed trees and prints them in `ruleutils.c` with the names the CURRENT search_path
//! needs: `s.f(a)` becomes `f(a)` once `s` is on the path. PGArbor stores canonical text, written under the
//! path of the statement that created it. Every function and catalog column that shows such text goes through
//! [`CatalogEnv::print_stored`]: the text is bound with the names its recorded
//! dependencies give it and printed again for this environment. Binding takes the SQL layer, which the engine
//! installs as a [`DefinitionPrinter`] ([`CatalogEnv::with_printer`]).
use pgarbor_types::{Datum, TypeId};
use std::borrow::Cow;
use std::fmt::Debug;
use std::sync::Arc;

use pgarbor_common::{FIRST_NORMAL_OID, Oid, PgError, Result};

use crate::builtin::{INFORMATION_SCHEMA_NAMESPACE, PG_CATALOG_NAMESPACE};
use crate::env::CatalogEnv;
use crate::model::{Function, ObjClass, Rule, StoredExpr};

/// What a stored text belongs to, which decides the columns and variables it can name.
#[derive(Clone, Copy, Debug)]
pub enum TextOwner<'a> {
    /// An expression over the columns of this relation: a default, CHECK, generation, index, partition key or
    /// statistics expression, or a policy condition.
    Relation(Oid),
    /// An expression without variables: the default of a type or of a parameter.
    Constant,
    /// The default of a parameter of this type. It has no variables either; a `ROW(...)` in it has a field
    /// for each attribute the composite type has now.
    Argument(Oid),
    /// A CHECK of this domain, over `VALUE`.
    Domain(Oid),
    /// The WHEN condition of a trigger on this relation, over `old` and `new`.
    Trigger(Oid),
    /// The query of this view.
    View(Oid),
    /// The SQL-standard body of this function; its parameters stay `$n`.
    Routine(&'a Function),
}

/// The `pretty` and `wrap_column` arguments of the `pg_get_*def` functions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrintStyle {
    /// Leave redundant parentheses out.
    pub pretty: bool,
    /// Where a pretty view wraps its lists; 0 puts every item on its own line.
    pub wrap_column: usize,
}

impl PrintStyle {
    pub fn new(pretty: bool) -> PrintStyle {
        PrintStyle { pretty, wrap_column: 0 }
    }
}

/// Binds stored text and prints it with the names `env` needs. Implemented by the SQL layer.
// CONTRACT
pub trait DefinitionPrinter: Debug + Send + Sync {
    /// `stored` as PostgreSQL writes its `pg_node_tree`; `target` is the type the value is converted to
    /// when it is used (a column default, the default of a domain or of a parameter).
    fn node_tree(&self, _env: &CatalogEnv, _owner: TextOwner<'_>, _stored: &StoredExpr, _target: Option<TypeId>) -> Result<String> {
        Err(no_printer())
    }
    /// The `{CONST ...}` node of `value`, with the collation `collation` (0: the type's own).
    fn const_node(&self, _env: &CatalogEnv, _value: &Datum, _ty: TypeId, _collation: Oid) -> Result<String> {
        Err(no_printer())
    }
    fn print(&self, env: &CatalogEnv, owner: TextOwner<'_>, stored: &StoredExpr, style: PrintStyle) -> Result<String>;
    /// `text`, an expression over relation `rel` (0 for none) that was printed for `env`, in another style.
    fn restyle(&self, env: &CatalogEnv, rel: Oid, text: &str, style: PrintStyle) -> Result<String>;
    /// `rule` of relation `table` with its shown condition and actions printed for `env`.
    fn print_rule(&self, env: &CatalogEnv, table: Oid, rule: &Rule, style: PrintStyle) -> Result<Rule>;
    /// PG `pg_get_expr` over a relation: `text` may read the variables of that relation only. Text that reads
    /// another one (a trigger condition's `new` row) is an error. Stored text is trusted when this is not overridden.
    fn check_relations(&self, _text: &str) -> Result<()> {
        Ok(())
    }
}

impl CatalogEnv {
    /// The same environment printing definitions with `printer`.
    pub fn with_printer(mut self, printer: Arc<dyn DefinitionPrinter>) -> CatalogEnv {
        self.printer = Some(printer);
        self
    }

    /// `stored` as `pg_get_expr`, `pg_get_viewdef` and the like print it here. Without a printer (tools that
    /// read a catalog without a session) only the stored form is available.
    pub fn print_stored<'s>(
        &self,
        owner: TextOwner<'_>,
        stored: &'s StoredExpr,
        style: PrintStyle,
    ) -> Result<Cow<'s, str>> {
        match &self.printer {
            Some(printer) if style.pretty || laid_out(owner, stored) || self.may_name_differently(owner, stored) => {
                match printer.print(self, owner, stored, style) {
                    Err(_) if self.listing || system_view(owner) => Ok(Cow::Borrowed(&stored.sql)),
                    printed => printed.map(Cow::Owned),
                }
            }
            None if style.pretty => Err(no_printer()),
            _ => Ok(Cow::Borrowed(&stored.sql)),
        }
    }

    /// The value of a `pg_node_tree` column holding `stored`. An expression the tree writer does not cover
    /// shows as its SQL text.
    pub fn tree_stored(&self, owner: TextOwner<'_>, stored: &StoredExpr, target: Option<TypeId>) -> String {
        let tree = self.printer.as_ref().and_then(|p| p.node_tree(self, owner, stored, target).ok());
        tree.unwrap_or_else(|| self.list_stored(owner, stored).into_owned())
    }

    /// A `pg_node_tree` column holding a list, and the text `pg_get_expr` shows for it. SQL text for
    /// both when one of the expressions is not covered.
    pub fn tree_list(&self, items: &[(TextOwner<'_>, &StoredExpr, Option<TypeId>)]) -> (String, String) {
        let shown: Vec<_> = items.iter().map(|(o, e, _)| self.list_stored(*o, e)).collect();
        let shown = shown.join(", ");
        let trees: Option<Vec<String>> = items
            .iter()
            .map(|(o, e, t)| self.printer.as_ref()?.node_tree(self, *o, e, *t).ok())
            .collect();
        let tree = trees.map_or_else(|| shown.clone(), |t| format!("({})", t.join(" ")));
        (tree, shown)
    }

    pub fn const_node(&self, value: &Datum, ty: TypeId, collation: Oid) -> Option<String> {
        self.printer.as_ref()?.const_node(self, value, ty, collation).ok()
    }

    /// `stored` as a catalog scan lists it ([`CatalogEnv::for_listing`]).
    pub fn list_stored<'s>(&self, owner: TextOwner<'_>, stored: &'s StoredExpr) -> Cow<'s, str> {
        self.print_stored(owner, stored, PrintStyle::default()).unwrap_or(Cow::Borrowed(&stored.sql))
    }

    /// An expression a catalog column showed, printed in `style` (`pg_get_expr(text, rel, pretty)`).
    pub fn restyle_text(&self, rel: Oid, text: &str, style: PrintStyle) -> Result<String> {
        self.printer.as_ref().ok_or_else(no_printer)?.restyle(self, rel, text, style)
    }

    /// PG `pg_get_expr` with a valid relation: `text` must read only that relation's variables.
    pub fn check_expr_relations(&self, text: &str) -> Result<()> {
        match &self.printer {
            Some(printer) => printer.check_relations(text),
            None => Ok(()),
        }
    }

    /// `rule` of `table` with the texts `pg_get_ruledef` shows here.
    pub fn print_rule<'r>(&self, table: Oid, rule: &'r Rule, style: PrintStyle) -> Result<Cow<'r, Rule>> {
        match &self.printer {
            Some(printer) => match printer.print_rule(self, table, rule, style) {
                Err(_) if self.listing => Ok(Cow::Borrowed(rule)),
                printed => printed.map(Cow::Owned),
            },
            None if style.pretty => Err(no_printer()),
            None => Ok(Cow::Borrowed(rule)),
        }
    }

    /// Whether the names in `stored` could need other qualifiers here than the ones it was written with.
    /// Text that names nothing outside `pg_catalog` reads the same wherever `pg_catalog` comes first.
    fn may_name_differently(&self, owner: TextOwner<'_>, stored: &StoredExpr) -> bool {
        let path = self.path();
        // The text of a system view is PostgreSQL's own, for a path that reaches `pg_catalog` alone.
        if system_view(owner) {
            return path.effective.first() != Some(&PG_CATALOG_NAMESPACE)
                || path.effective.contains(&INFORMATION_SCHEMA_NAMESPACE);
        }
        let shadowed = |order: &[Oid]| order.first() != Some(&PG_CATALOG_NAMESPACE);
        if shadowed(&path.effective) || shadowed(&path.effective_for_relations) {
            return true;
        }
        // A column of the owning relation is written without the relation, except in a nested query.
        let own = match owner {
            TextOwner::Relation(rel) | TextOwner::Trigger(rel) if !stored.sql.contains("SELECT") => Some(rel),
            _ => None,
        };
        stored.depends_on.iter().any(|d| !(d.class == ObjClass::Relation && d.sub_id != 0 && Some(d.oid) == own))
            || ["pg_catalog.", "information_schema.", "OPERATOR("].iter().any(|q| stored.sql.contains(q))
    }
}

/// Whether the text of an expression of a table has parts that the catalog functions put on lines of their own.
fn laid_out(owner: TextOwner<'_>, stored: &StoredExpr) -> bool {
    matches!(owner, TextOwner::Relation(_)) && ["SELECT ", "CASE "].iter().any(|word| stored.sql.contains(word))
}

/// System views may use what only the server itself binds.
fn system_view(owner: TextOwner<'_>) -> bool {
    matches!(owner, TextOwner::View(view) if view < FIRST_NORMAL_OID)
}

fn no_printer() -> PgError {
    PgError::unimplemented("SQL-43", "pretty-printed definitions in this session")
}
