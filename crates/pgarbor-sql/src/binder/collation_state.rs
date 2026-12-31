//! Collation strength lattice, scope state, and catalog/routine helpers for [`super`].
use pgarbor_catalog::builtin::LANG_C;
use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{FuncKind, Relation};
use pgarbor_common::ids::FIRST_NORMAL_OID;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::text::locale;
use pgarbor_types::{oids, TypeEnv};

use super::super::context::Binder;
use crate::ir::{BoundExpr, CollateExpr, ExprKind, OpRef};

/// PG `CollateStrength` with the collation it applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    /// Not collatable.
    None,
    /// Collatable, but its own inputs conflicted: it adds nothing to a merge, and is an error to compare.
    Unset,
    Implicit(Oid),
    /// Two implicit collations that differ, kept for the error of whoever needs one.
    Conflict(Oid, Oid),
    Explicit(Oid),
}

impl State {
    pub(super) fn implicit(collation: Oid) -> State {
        match collation {
            0 => State::None,
            oids::INDETERMINATE_COLLATION => State::Unset,
            c => State::Implicit(c),
        }
    }

    /// `exprCollation`: 0 when not collatable.
    pub(super) fn collation(self) -> Oid {
        match self {
            State::None => 0,
            State::Unset | State::Conflict(..) => oids::INDETERMINATE_COLLATION,
            State::Implicit(c) | State::Explicit(c) => c,
        }
    }

    /// The state of a node with a result of a type whose collation is `type_collation`, from its inputs.
    pub(super) fn result(self, type_collation: Oid) -> State {
        match self {
            _ if type_collation == 0 => State::None,
            State::None => State::Implicit(type_collation),
            inputs => inputs,
        }
    }
}

/// The columns that the expressions of one query level refer to.
#[derive(Default)]
pub(super) struct Level {
    /// Collations by range table index and column; a missing one is that of the column's type.
    pub(super) ranges: Vec<Vec<Oid>>,
}

pub(super) struct Assign<'b, 'a> {
    pub(super) b: &'b Binder<'a>,
    pub(super) levels: Vec<Level>,
    /// The column collations of the CTEs of each enclosing WITH clause, innermost last. The `levels_up`
    /// of a CTE reference counts these, not query levels.
    pub(super) withs: Vec<Vec<Vec<Oid>>>,
    /// Collations of the operands of the enclosing simple `CASE` expressions.
    pub(super) case_operands: Vec<Oid>,
}

/// Whether the built-in `routine` maps the case of characters or asks for their class.
pub(super) fn uses_ctype(routine: Oid) -> bool {
    const PREFIXES: [&str; 8] =
        ["regexp_", "textregex", "texticregex", "nameregex", "nameicregex", "texticlike", "texticnlike", "nameic"];
    pgarbor_types::catalog_data::builtin_proc(routine).is_some_and(|p| {
        matches!(p.prosrc, "lower" | "upper" | "initcap" | "casefold") || PREFIXES.iter().any(|x| p.prosrc.starts_with(x))
    })
}

impl Assign<'_, '_> {
    /// PG `merge_collation_state`.
    pub(super) fn merge(&self, a: State, b: State) -> Result<State> {
        Ok(match (a, b) {
            (State::None, x) | (x, State::None) => x,
            (State::Unset, x) | (x, State::Unset) => x,
            (State::Explicit(x), State::Explicit(y)) if x != y => return Err(self.mismatch("explicit", x, y)?),
            (State::Explicit(x), _) | (_, State::Explicit(x)) => State::Explicit(x),
            (c @ State::Conflict(..), _) | (_, c @ State::Conflict(..)) => c,
            (State::Implicit(x), State::Implicit(y)) => match (x, y) {
                _ if x == y || y == oids::DEFAULT_COLLATION => State::Implicit(x),
                (oids::DEFAULT_COLLATION, _) => State::Implicit(y),
                _ => State::Conflict(x, y),
            },
        })
    }

    pub(super) fn mismatch(&self, strength: &str, x: Oid, y: Oid) -> Result<PgError> {
        let (x, y) = (super::super::expr_func::collation_name(self.b, x)?, super::super::expr_func::collation_name(self.b, y)?);
        let msg = format!("collation mismatch between {strength} collations \"{x}\" and \"{y}\"");
        Ok(PgError::new(SqlState::COLLATION_MISMATCH, msg))
    }

    /// What the IR stores for a collation: 0 for those in code point order.
    pub(super) fn stored(&self, state: State) -> Oid {
        let collation = state.collation();
        let special = match collation {
            oids::INDETERMINATE_COLLATION => true,
            c => self.b.env.is_icu_collation(c),
        };
        if special { collation } else { 0 }
    }

    /// Put a sort column of a hypothetical-set aggregate under the collation it shares with its direct
    /// argument, without changing what either evaluates under (PG `assign_hypothetical_collations`).
    pub(super) fn relabel(&self, e: &mut BoundExpr, pair: State) {
        let stored = self.stored(pair);
        if stored == e.collation {
            return;
        }
        // Conflicting implicit collations are an error of the comparison, not a collation to write.
        if stored == oids::INDETERMINATE_COLLATION {
            e.collation = stored;
            return;
        }
        let collation = match pair.collation() {
            0 => oids::DEFAULT_COLLATION,
            c => c,
        };
        let ty = e.ty;
        let arg = std::mem::replace(e, BoundExpr::null(ty));
        *e = BoundExpr::new(ExprKind::Collate(Box::new(CollateExpr { arg, collation })), ty).collated(stored);
    }

    pub(super) fn type_collation(&self, ty: Oid) -> Oid {
        TypeEnv::type_info(self.b.env, ty).map_or(0, |t| t.collation)
    }

    pub(super) fn relation_columns(&self, relation: Oid) -> Vec<Oid> {
        let relation = self.b.env.snapshot().relation(relation);
        relation.map_or_else(Vec::new, |r| r.columns.iter().map(|c| c.collation).collect())
    }

    /// The relation that declares the attributes of the composite type `ty`, or of a domain over one.
    fn composite_relation(&self, mut ty: Oid) -> Option<&Relation> {
        let mut info = TypeEnv::type_info(self.b.env, ty)?;
        while info.basetype != 0 && info.basetype != ty {
            ty = info.basetype;
            info = TypeEnv::type_info(self.b.env, ty)?;
        }
        self.b.env.snapshot().relation(info.relid)
    }

    /// The collation attribute `field` of the composite type `ty` was declared with.
    pub(super) fn attribute_collation(&self, ty: Oid, field: i16) -> Option<Oid> {
        let attribute = self.composite_relation(ty)?.columns.iter().find(|c| c.attnum == field)?;
        Some(attribute.collation)
    }

    /// The collation of each column a function returning `ty` contributes to FROM, when those `width`
    /// columns are the attributes of a composite type.
    pub(super) fn result_attributes(&self, ty: Oid, width: usize) -> Option<Vec<Oid>> {
        let columns = &self.composite_relation(ty)?.columns;
        let mut live: Vec<_> = columns.iter().filter(|c| c.attnum > 0 && !c.dropped).collect();
        live.sort_by_key(|c| c.attnum);
        (live.len() == width).then(|| live.into_iter().map(|c| c.collation).collect())
    }

    /// The query level `levels_up` levels out.
    pub(super) fn level(&self, levels_up: u32) -> Option<&Level> {
        self.levels.iter().rev().nth(levels_up as usize)
    }

    pub(super) fn all<'e>(&mut self, args: impl IntoIterator<Item = &'e mut BoundExpr>) -> Result<State> {
        let mut state = State::None;
        for arg in args {
            let arg = self.expr(arg)?;
            state = self.merge(state, arg)?;
        }
        Ok(state)
    }

    /// Expressions that add nothing to the collation of the node around them.
    pub(super) fn apart<'e>(&mut self, exprs: impl IntoIterator<Item = &'e mut BoundExpr>) -> Result<()> {
        exprs.into_iter().try_for_each(|e| self.expr(e).map(drop))
    }

    /// The strings a user-defined routine compares follow the collation of its call. SQL and PL/pgSQL
    /// bodies are bound with it and an extension's (C) function learns it; the other ways to run a
    /// routine do not pass it on yet.
    pub(super) fn check_routine(&self, routine: Oid, inputs: State) -> Result<()> {
        let snapshot = self.b.env.snapshot();
        let in_c = |f: Oid| f < FIRST_NORMAL_OID || snapshot.function(f).is_some_and(|f| f.language == LANG_C);
        // An aggregate compares in its support functions.
        let learns = || match snapshot.aggregate_def(routine) {
            Some(a) => [a.transfn, a.finalfn, a.mtransfn, a.minvtransfn, a.mfinalfn].into_iter().all(in_c),
            None => in_c(routine),
        };
        // With no collation or the default one, every routine compares alike.
        let known = matches!(self.stored(inputs), 0 | oids::DEFAULT_COLLATION | oids::INDETERMINATE_COLLATION);
        if known || learns() || self.learns_collation(routine) {
            return Ok(());
        }
        Err(PgError::unimplemented("SQL-14", "user-defined functions and operators with ICU collations"))
    }

    fn learns_collation(&self, routine: Oid) -> bool {
        let catalog = self.b.env.snapshot();
        let Some(f) = catalog.function(routine).filter(|f| f.kind == FuncKind::Function) else { return false };
        let engine = catalog.language(f.language).map(|l| l.engine());
        matches!(engine, Some(LanguageEngine::Sql | LanguageEngine::PlPgSql))
    }

    pub(super) fn operator(&self, op: &mut OpRef, inputs: State) -> Result<()> {
        self.check_routine(op.proc, inputs)?;
        op.collation = self.input_collation(op.proc, inputs);
        Ok(())
    }

    /// The input collation of a call of `routine`: what [`stored`](Self::stored) keeps, and for the routines
    /// that look at the class or case of characters also a collation in code point order that classifies them
    /// differently than the default one (`C` against `C.UTF-8`).
    pub(super) fn input_collation(&self, routine: Oid, inputs: State) -> Oid {
        match (self.stored(inputs), inputs.collation()) {
            // A body merges the collation of its call with those it declares, so it has to know of any but
            // the default one.
            (0, c) if c != 0 && c != oids::DEFAULT_COLLATION && routine >= FIRST_NORMAL_OID
                && self.learns_collation(routine) => c,
            (0, c) if c != 0 && c != oids::DEFAULT_COLLATION && uses_ctype(routine) => {
                let ctype = match locale::builtin_ctype(c) {
                    Some(ctype) => ctype,
                    None if c < FIRST_NORMAL_OID => locale::Ctype::Unicode,
                    None => TypeEnv::collation_ctype(self.b.env, c),
                };
                if ctype == TypeEnv::database_text(self.b.env).ctype { 0 } else { c }
            }
            (stored, _) => stored,
        }
    }
}
