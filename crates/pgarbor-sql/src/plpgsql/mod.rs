//! PL/pgSQL front end: tokenizer, parser and syntax tree (execution lives in `pgarbor-exec::plpgsql`).
pub mod ast;
pub mod errcodes;
pub mod lex;
pub mod parse;

pub use ast::*;
pub use parse::{parse_body, PlParseError};

/// What the routine that owns a body allows its RETURN statements to be.
#[derive(Clone, Copy, Debug)]
pub struct ReturnShape {
    pub retset: bool,
    pub has_out: bool,
    pub is_procedure: bool,
    pub is_void: bool,
}

/// PG `make_return_stmt`: why a RETURN with a value is rejected in a routine of this shape, or None
/// when a value is allowed. The checks run in PG's order: set result, OUT parameters, procedure, void.
pub fn return_value_rejection(retset: bool, has_out: bool, is_procedure: bool, is_void: bool) -> Option<&'static str> {
    if retset {
        Some("RETURN cannot have a parameter in function returning set")
    } else if has_out {
        Some("RETURN cannot have a parameter in function with OUT parameters")
    } else if is_procedure {
        Some("RETURN cannot have a parameter in a procedure")
    } else if is_void {
        Some("RETURN cannot have a parameter in function returning void")
    } else {
        None
    }
}

/// A RETURN statement that the routine's shape forbids.
pub struct RejectedReturn {
    /// Byte offset in the body that the error points at.
    pub offset: usize,
    pub message: &'static str,
    pub hint: Option<&'static str>,
}

/// The first forbidden RETURN of a body in source order, which PG raises when it compiles the body.
pub fn rejected_return(block: &PlBlock, shape: ReturnShape) -> Option<RejectedReturn> {
    rejected_in_block(block, shape)
}

fn rejected_in_block(b: &PlBlock, shape: ReturnShape) -> Option<RejectedReturn> {
    rejected_in(&b.body, shape).or_else(|| b.handlers.as_ref().and_then(|hs| hs.iter().find_map(|h| rejected_in(&h.body, shape))))
}

fn rejected_in(stmts: &[PlStmt], shape: ReturnShape) -> Option<RejectedReturn> {
    let ReturnShape { retset, has_out, is_procedure, is_void } = shape;
    let non_setof = |offset, message| (!retset).then_some(RejectedReturn { offset, message, hint: None });
    stmts.iter().find_map(|s| match &s.kind {
        PlStmtKind::Return { expr: Some(e) } => return_value_rejection(retset, has_out, is_procedure, is_void).map(|message| {
            RejectedReturn { offset: e.offset, message, hint: retset.then_some("Use RETURN NEXT or RETURN QUERY.") }
        }),
        PlStmtKind::ReturnNext { .. } => non_setof(s.offset, "cannot use RETURN NEXT in a non-SETOF function"),
        PlStmtKind::ReturnQuery { .. } => non_setof(s.offset, "cannot use RETURN QUERY in a non-SETOF function"),
        PlStmtKind::Block(b) => rejected_in_block(b, shape),
        PlStmtKind::If { arms, else_body } | PlStmtKind::Case { arms, else_body, .. } => arms
            .iter()
            .find_map(|(_, body)| rejected_in(body, shape))
            .or_else(|| else_body.as_deref().and_then(|body| rejected_in(body, shape))),
        PlStmtKind::Loop { body, .. }
        | PlStmtKind::While { body, .. }
        | PlStmtKind::ForInt { body, .. }
        | PlStmtKind::ForQuery { body, .. }
        | PlStmtKind::ForCursor { body, .. }
        | PlStmtKind::Foreach { body, .. } => rejected_in(body, shape),
        _ => None,
    })
}
