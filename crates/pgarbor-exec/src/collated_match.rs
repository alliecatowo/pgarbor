//! LIKE, ILIKE and regular expression operators whose input collation is nondeterministic.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::text::collate::IcuCollator;
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::eval_call::text_arg;

thread_local! {
    /// The collator used last and its locale: a query applies the same one to every row.
    static LAST: RefCell<Option<(String, Rc<IcuCollator>)>> = const { RefCell::new(None) };
}

fn collator(locale: &str) -> Result<Rc<IcuCollator>> {
    let last = LAST.with(|l| l.borrow().as_ref().filter(|(tag, _)| tag == locale).map(|(_, c)| Rc::clone(c)));
    if let Some(c) = last {
        return Ok(c);
    }
    let opened = Rc::new(IcuCollator::open(locale)?);
    LAST.with(|l| *l.borrow_mut() = Some((locale.to_string(), Rc::clone(&opened))));
    Ok(opened)
}

/// Run the strict matching function `proc` under `collation`. `None`: the collation is deterministic and the
/// function's usual implementation applies.
pub(crate) fn call_match(cx: &ExecContext, collation: Oid, proc: &BuiltinProc, args: &[Datum]) -> Result<Option<Datum>> {
    let info = cx
        .se
        .env
        .collation_info(collation)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for collation {collation}")))?;
    if info.deterministic {
        return Ok(None);
    }
    if args.iter().any(Datum::is_null) {
        return Ok(Some(Datum::Null));
    }
    let negated = match proc.prosrc {
        "textlike" | "namelike" => false,
        "textnlike" | "namenlike" => true,
        "texticlike" | "texticnlike" | "nameiclike" | "nameicnlike" => {
            return Err(not_supported("nondeterministic collations are not supported for ILIKE"));
        }
        "textregexeq" | "textregexne" | "texticregexeq" | "texticregexne" | "nameregexeq" | "nameregexne"
        | "nameicregexeq" | "nameicregexne" => {
            return Err(not_supported("nondeterministic collations are not supported for regular expressions"));
        }
        _ => return Err(PgError::unimplemented("SQL-14", format!("function {} with a nondeterministic collation", proc.name))),
    };
    let locale = info.locale.as_deref().ok_or_else(|| PgError::internal("ICU collation without a locale"))?;
    let matched = collator(locale)?.like(text_arg(args, 0)?, text_arg(args, 1)?)?;
    Ok(Some(Datum::Bool(matched != negated)))
}

fn not_supported(message: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message)
}
