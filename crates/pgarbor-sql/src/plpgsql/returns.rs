//! The RETURN rules PG checks while it compiles a routine body, before any statement runs
//! (PG `make_return_stmt`, `make_return_next_stmt`, `make_return_query_stmt`).
use pgarbor_common::{PgError, SqlState};

use super::ast::{PlBlock, PlStmt, PlStmtKind};

/// What the shape of the routine lets RETURN do.
#[derive(Clone, Copy, Debug)]
pub struct ReturnShape {
    pub retset: bool,
    pub has_out: bool,
    pub is_procedure: bool,
    pub is_void: bool,
}

impl ReturnShape {
    /// Why a RETURN with a value is refused, or None when it needs one. The checks run in PG's order.
    pub fn value_rejection(self) -> Option<&'static str> {
        if self.retset {
            Some("RETURN cannot have a parameter in function returning set")
        } else if self.has_out {
            Some("RETURN cannot have a parameter in function with OUT parameters")
        } else if self.is_procedure {
            Some("RETURN cannot have a parameter in a procedure")
        } else if self.is_void {
            Some("RETURN cannot have a parameter in function returning void")
        } else {
            None
        }
    }

    /// The error of one statement, with its byte offset in the body.
    fn check(self, s: &PlStmt) -> Option<(usize, PgError)> {
        let mismatch = |message: &str| PgError::new(SqlState::DATATYPE_MISMATCH, message);
        // PG gives a procedure's case the syntax error class.
        let code = match self.is_procedure && !self.retset && !self.has_out {
            true => SqlState::SYNTAX_ERROR,
            false => SqlState::DATATYPE_MISMATCH,
        };
        match &s.kind {
            PlStmtKind::Return { expr: Some(e) } => self.value_rejection().map(|m| {
                let error = PgError::new(code, m);
                let error = match self.retset {
                    true => error.with_hint("Use RETURN NEXT or RETURN QUERY."),
                    false => error,
                };
                (e.offset, error)
            }),
            PlStmtKind::Return { expr: None } if self.value_rejection().is_none() => {
                Some((s.offset, PgError::new(SqlState::SYNTAX_ERROR, "missing expression at or near \";\"")))
            }
            PlStmtKind::ReturnNext { .. } if !self.retset => {
                Some((s.offset, mismatch("cannot use RETURN NEXT in a non-SETOF function")))
            }
            PlStmtKind::ReturnQuery { .. } if !self.retset => {
                Some((s.offset, mismatch("cannot use RETURN QUERY in a non-SETOF function")))
            }
            _ => None,
        }
    }

    /// The first RETURN statement in source order that the routine's shape refuses.
    pub fn check_block(self, b: &PlBlock, body: &str) -> Option<(usize, PgError)> {
        let (offset, error) = self.first_in_block(b)?;
        // A missing value is reported where it should stand: at the `;` after RETURN.
        let at = match body.get(offset..) {
            Some(rest) if error.message.starts_with("missing expression") => offset + rest.find(';').unwrap_or(0),
            _ => offset,
        };
        Some((at, error))
    }

    fn first_in_block(self, b: &PlBlock) -> Option<(usize, PgError)> {
        self.check_list(&b.body)
            .or_else(|| b.handlers.as_ref().and_then(|hs| hs.iter().find_map(|h| self.check_list(&h.body))))
    }

    fn check_list(self, stmts: &[PlStmt]) -> Option<(usize, PgError)> {
        stmts.iter().find_map(|s| match &s.kind {
            PlStmtKind::Block(b) => self.first_in_block(b),
            PlStmtKind::If { arms, else_body } | PlStmtKind::Case { arms, else_body, .. } => arms
                .iter()
                .find_map(|(_, body)| self.check_list(body))
                .or_else(|| else_body.as_deref().and_then(|e| self.check_list(e))),
            PlStmtKind::Loop { body, .. }
            | PlStmtKind::While { body, .. }
            | PlStmtKind::ForInt { body, .. }
            | PlStmtKind::ForQuery { body, .. }
            | PlStmtKind::ForCursor { body, .. }
            | PlStmtKind::Foreach { body, .. } => self.check_list(body),
            _ => self.check(s),
        })
    }
}
