//! COPY channel for the local commands: inline script data feeds `COPY ... FROM stdin`, and
//! `COPY ... TO STDOUT` data is collected for the command to print.

use std::sync::{Arc, Mutex, PoisonError};

use pgarbor::{CopyChannel, Session};
use pgarbor_common::Result;

use crate::sql_script::{ItemKind, ScriptItem};

#[derive(Default)]
struct ScriptChannel {
    input: Option<Vec<u8>>,
    output: Arc<Mutex<Vec<u8>>>,
}

impl CopyChannel for ScriptChannel {
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.input.take())
    }
    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.output.lock().unwrap_or_else(PoisonError::into_inner).extend_from_slice(data);
        Ok(())
    }
}

/// The data one script item's COPY statements sent to the client.
pub struct CopyOutput(Arc<Mutex<Vec<u8>>>);

impl CopyOutput {
    pub fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Install the channel for `item`; the caller removes it with `set_copy_channel(None)`.
pub fn install(session: &mut Session, item: &ScriptItem) -> CopyOutput {
    let input = match &item.kind {
        ItemKind::CopyFromStdin { data } => Some(data.clone()),
        _ => None,
    };
    let output = Arc::new(Mutex::new(Vec::new()));
    session.set_copy_channel(Some(Box::new(ScriptChannel { input, output: output.clone() })));
    CopyOutput(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_to_stdout_is_collected() {
        let db = pgarbor::Database::in_memory().expect("database");
        let mut session = db.connect(None, pgarbor::SessionOptions::default()).expect("session");
        let item = crate::sql_script::split_script("copy (select 1) to stdout").expect("script").remove(0);
        let copy = install(&mut session, &item);
        let out = session.simple_query_raw(&item.text);
        session.set_copy_channel(None);
        assert!(out.error.is_none());
        assert_eq!(copy.take(), b"1\n");
    }
}
