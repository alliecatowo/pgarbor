//! Security label providers (PG `seclabel.c`: `register_label_provider` and `label_provider_list`).
//!
//! A provider is loaded by Rust code that calls [`register_label_provider`] (PG: a loadable module
//! from `_PG_init`). PGArbor loads none by itself, so until something registers one every SECURITY
//! LABEL fails with PG's "no security label providers have been loaded". The list is process-wide,
//! as PG's is per backend process. Providers are only added, never removed, as in PG.
//! Amendment: `contracts/amendments/pgarbor-catalog-seclabel.md`.
use std::sync::{Arc, RwLock};

use crate::model::ObjectAddress;
use pgarbor_common::{PgError, Result, SqlState};

/// A provider's check of a new label (PG `check_object_relabel_type`). An error vetoes the label.
/// `None` is the NULL label (removal).
pub type LabelCheck = Arc<dyn Fn(&ObjectAddress, Option<&str>) -> Result<()> + Send + Sync>;

/// One registered provider.
#[derive(Clone)]
pub struct LabelProvider {
    pub name: String,
    pub check: LabelCheck,
}

static PROVIDERS: RwLock<Vec<LabelProvider>> = RwLock::new(Vec::new());

/// Register a label provider (PG `register_label_provider`). Registration order is the order PG
/// uses to pick the only provider when a statement names none.
pub fn register_label_provider(name: &str, check: LabelCheck) {
    let mut list = PROVIDERS.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    list.push(LabelProvider { name: name.to_string(), check });
}

/// The provider a SECURITY LABEL statement uses (PG `ExecSecLabelStmt`, first half): the named one,
/// or the only one loaded.
pub fn find_provider(name: Option<&str>) -> Result<LabelProvider> {
    let list = PROVIDERS.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    let invalid = |msg: String| PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg);
    match name {
        None => match list.as_slice() {
            [] => Err(invalid("no security label providers have been loaded".to_string())),
            [only] => Ok(only.clone()),
            _ => Err(invalid("must specify provider when multiple security label providers have been loaded".to_string())),
        },
        Some(wanted) => list
            .iter()
            .find(|p| p.name == wanted)
            .cloned()
            .ok_or_else(|| invalid(format!("security label provider \"{wanted}\" is not loaded"))),
    }
}
