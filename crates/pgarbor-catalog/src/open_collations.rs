//! The collations an environment has opened. A row comparison asks for the same one again and again, and
//! what a snapshot says about it does not change.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use pgarbor_common::{Oid, Result};
use pgarbor_types::text::{collate::TextCollation, locale::DatabaseText};

/// `None`: the collation is in code point order.
type Opened = Option<Arc<TextCollation>>;

/// Belongs to one snapshot: a clone starts empty, because it may be given another.
#[derive(Default)]
pub(crate) struct OpenCollations(Mutex<HashMap<Oid, Opened>>, OnceLock<DatabaseText>);

impl OpenCollations {
    pub(crate) fn database_text(&self, read: impl FnOnce() -> DatabaseText) -> DatabaseText {
        *self.1.get_or_init(read)
    }

    pub(crate) fn get(&self, oid: Oid, open: impl FnOnce() -> Result<Opened>) -> Result<Opened> {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = known.get(&oid) {
            return Ok(c.clone());
        }
        let opened = open()?;
        known.insert(oid, opened.clone());
        Ok(opened)
    }
}

impl Clone for OpenCollations {
    fn clone(&self) -> OpenCollations {
        OpenCollations::default()
    }
}

impl std::fmt::Debug for OpenCollations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OpenCollations")
    }
}
