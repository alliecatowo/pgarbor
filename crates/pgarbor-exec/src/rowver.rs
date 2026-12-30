//! System columns of stored rows and the versions a statement works on (amendment
//! `pgarbor-common-row-versions`).
use pgarbor_common::{Oid, PgError, Result, RowHeader};
use pgarbor_types::{tid, Datum};

use crate::runtime::{Executor, Row};
use crate::txn::ExecTxn;

/// `pg_attribute.attnum` of the system columns (PG `sysattr.h`).
pub const CTID: i16 = -1;
pub const XMIN: i16 = -2;
pub const CMIN: i16 = -3;
pub const XMAX: i16 = -4;
pub const CMAX: i16 = -5;
pub const TABLEOID: i16 = -6;

/// What one plan's execution remembers about row versions.
#[derive(Debug, Default)]
pub(crate) struct StatementVersions {
    /// Command id of the rows it writes (PG `es_output_cid`).
    command: Option<u32>,
    /// The version locked or written last, by table and row id.
    latest: Option<(Oid, u64, RowHeader)>,
    /// The version its last change to a row ended, and the one it wrote, by table.
    old: Option<(Oid, RowHeader)>,
    new: Option<(Oid, RowHeader)>,
}

impl StatementVersions {
    pub(crate) fn latest(&self, relid: Oid, rowid: u64) -> Option<RowHeader> {
        self.latest.filter(|(r, id, _)| (*r, *id) == (relid, rowid)).map(|(.., header)| header)
    }

    /// The slots of the versions of a row of `relid` that the change just made ended (`old`) and wrote.
    pub(crate) fn changed_slots(&self, relid: Oid, old: bool, new: bool) -> [Option<u64>; 2] {
        let slot = |version: &Option<(Oid, RowHeader)>| version.filter(|(table, _)| *table == relid).map(|(_, v)| v.slot);
        [slot(&self.old).filter(|_| old), slot(&self.new).filter(|_| new)]
    }

    /// The headers of the versions of a row of `relid` that the change just made ended (`old`) and wrote.
    pub(crate) fn changed_headers(&self, relid: Oid, old: bool, new: bool) -> [Option<RowHeader>; 2] {
        let header = |version: &Option<(Oid, RowHeader)>| version.filter(|(table, _)| *table == relid).map(|(_, v)| v);
        [header(&self.old).filter(|_| old), header(&self.new).filter(|_| new)]
    }

    pub(crate) fn locked(&mut self, relid: Oid, rowid: u64, version: RowHeader) {
        self.latest = Some((relid, rowid, version));
    }

    pub(crate) fn wrote(&mut self, relid: Oid, rowid: u64, version: RowHeader) {
        self.latest = Some((relid, rowid, version));
        self.new = Some((relid, version));
    }

    pub(crate) fn ended(&mut self, relid: Oid, version: RowHeader) {
        self.latest = None;
        self.old = Some((relid, version));
    }

    /// Whether this transaction wrote the version of a row of `relid` that the last change ended.
    pub(crate) fn ended_ours(&self, relid: Oid, txn: &dyn ExecTxn) -> bool {
        self.old.is_some_and(|(table, version)| table == relid && txn.is_own_xid(version.xmin))
    }

    pub(crate) fn forget(&mut self) {
        (self.latest, self.old, self.new) = (None, None, None);
    }

    /// The next change belongs to another command (a referential action, which PG runs as its own query).
    pub(crate) fn next_command(&mut self) {
        self.command = None;
    }

    /// Start of the next row change: nothing ended or written yet.
    pub(crate) fn next_change(&mut self) {
        (self.old, self.new) = (None, None);
    }
}

/// A row version as RETURNING sees it: the one the change ended (`OLD`) or the one it wrote (`NEW`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Version {
    Old,
    New,
}

impl Executor<'_, '_, '_> {
    /// Command id of the running statement. The first call takes it, so a statement that writes calls
    /// this before it runs anything nested.
    pub(crate) fn output_command(&mut self) -> Result<u32> {
        if let Some(cid) = self.rt.versions.command {
            return Ok(cid);
        }
        let cid = self.cx.txn.next_command()?;
        self.rt.versions.command = Some(cid);
        Ok(cid)
    }

    /// Append the system columns `attrs` of a stored row version to `row`.
    pub(crate) fn push_system_columns(&self, row: &mut Row, relid: Oid, version: &RowHeader, attrs: &[i16]) -> Result<()> {
        push_sys_cols_from_header(&*self.cx.txn, row, relid, version, attrs)
    }

    /// Bring the system columns in `slots` (input slot, `attnum`) of a row up to date with the version
    /// this statement just locked, after another transaction had changed the row (EvalPlanQual).
    pub(crate) fn refresh_system_columns(&self, row: &mut [Datum], relid: Oid, rowid: u64, slots: &[(u32, i16)]) -> Result<()> {
        let Some(version) = self.rt.versions.latest(relid, rowid).filter(|_| !slots.is_empty()) else { return Ok(()) };
        for (slot, attnum) in slots {
            let mut value = Row::new();
            self.push_system_columns(&mut value, relid, &version, &[*attnum])?;
            let place = row.get_mut(*slot as usize).ok_or_else(|| PgError::internal("system column slot out of the row"))?;
            *place = value.pop().unwrap_or(Datum::Null);
        }
        Ok(())
    }

    /// The version a RETURNING list shows without `OLD` or `NEW`: the one written, if any.
    pub(crate) fn shown_version(&self) -> Version {
        if self.rt.versions.new.is_some() { Version::New } else { Version::Old }
    }

    /// Append the system columns `attrs` of the row the statement just changed; NULLs when the change has no such version.
    pub(crate) fn push_changed_columns(&self, row: &mut Row, which: Version, attrs: &[i16]) -> Result<()> {
        let version = match which {
            Version::Old => self.rt.versions.old,
            Version::New => self.rt.versions.new,
        };
        match version {
            Some((relid, version)) => self.push_system_columns(row, relid, &version, attrs),
            None => {
                row.extend(attrs.iter().map(|_| Datum::Null));
                Ok(())
            }
        }
    }
}

/// Append the system columns `attrs` of a stored row version to `row` using `txn` for live state.
pub(crate) fn push_sys_cols_from_header(
    txn: &dyn ExecTxn,
    row: &mut Row,
    relid: Oid,
    version: &RowHeader,
    attrs: &[i16],
) -> Result<()> {
    if attrs.is_empty() {
        return Ok(());
    }
    // Only these depend on what running transactions did to the row.
    let (xmax, cid) = match attrs.iter().any(|a| matches!(*a, CMIN | XMAX | CMAX)) {
        true => txn.version_state(relid, version),
        false => (0, 0),
    };
    for attr in attrs {
        row.push(match *attr {
            CTID => tid::from_rowid(version.slot)?,
            XMIN => xid(version.xmin),
            XMAX => xid(xmax),
            CMIN | CMAX => Datum::Oid(cid),
            // Filled in by `toast::add_stored_forms`, which reads the whole row.
            crate::toast::STORED_FORMS => Datum::Null,
            _ => Datum::Oid(relid),
        });
    }
    Ok(())
}

/// The `xid` value of a 64-bit transaction id: its low half, as PG shows it.
pub(crate) fn xid(id: u64) -> Datum {
    Datum::Oid(id as u32)
}
