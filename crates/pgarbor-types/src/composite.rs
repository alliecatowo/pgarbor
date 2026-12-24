//! Composite values (amendment `pgarbor-types-attribute-versions`).
use std::num::NonZeroU32;
use std::ops::Deref;

use pgarbor_common::Oid;

use crate::datum::Datum;

/// Which named composite type a value was made as, and the version its last attribute had then
/// (PG `HeapTupleHeaderSetVersion`). 0 is the version of attributes older than attribute versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    type_oid: NonZeroU32,
    pub version: u64,
}

impl Stamp {
    /// `None` for an anonymous row (`type_oid` 0 or `record`), which has no attributes that could change.
    pub fn new(type_oid: Oid, version: u64) -> Option<Stamp> {
        let type_oid = NonZeroU32::new(type_oid).filter(|oid| oid.get() != crate::oids::RECORD)?;
        Some(Stamp { type_oid, version })
    }
    pub fn type_oid(&self) -> Oid {
        self.type_oid.get()
    }
}

/// The fields of a composite value.
///
/// With a [`Stamp`] there is one field for each attribute the type had when the value was made, dropped
/// ones included. Without one the value is an anonymous row, or comes from a file written before
/// attribute versions. Values are equal when their fields are.
#[derive(Clone, Debug, Default)]
pub struct Record {
    fields: Vec<Datum>,
    /// Under `record`'s own OID, the version is the typmod of the anonymous row type the value was made
    /// as. That lives as long as the value does in memory and is never stored.
    stamp: Option<Stamp>,
}

impl Record {
    /// Use [`crate::record_version::stamped`], which looks up the version, unless it is known.
    pub fn with_stamp(fields: Vec<Datum>, stamp: Option<Stamp>) -> Record {
        Record { fields, stamp }
    }
    pub fn stamp(&self) -> Option<Stamp> {
        self.stamp.filter(|stamp| stamp.type_oid() != crate::oids::RECORD)
    }
    /// The value as one of the anonymous row type with this typmod.
    pub fn with_shape(mut self, typmod: i32) -> Record {
        let shape = NonZeroU32::new(crate::oids::RECORD).zip(u64::try_from(typmod).ok());
        self.stamp = shape.map(|(type_oid, version)| Stamp { type_oid, version });
        self
    }
    /// The typmod of the anonymous row type the value says it has.
    pub fn shape(&self) -> Option<i32> {
        let shape = self.stamp.filter(|stamp| stamp.type_oid() == crate::oids::RECORD)?;
        i32::try_from(shape.version).ok()
    }
    pub fn into_fields(self) -> Vec<Datum> {
        self.fields
    }
    /// To replace fields by others of the same types; the stamp stays.
    pub fn fields_mut(&mut self) -> &mut [Datum] {
        &mut self.fields
    }
}

impl Deref for Record {
    type Target = Vec<Datum>;
    fn deref(&self) -> &Vec<Datum> {
        &self.fields
    }
}

impl PartialEq for Record {
    fn eq(&self, other: &Record) -> bool {
        self.fields == other.fields
    }
}

impl From<Vec<Datum>> for Record {
    fn from(fields: Vec<Datum>) -> Record {
        Record { fields, stamp: None }
    }
}

impl FromIterator<Datum> for Record {
    fn from_iter<I: IntoIterator<Item = Datum>>(fields: I) -> Record {
        Vec::from_iter(fields).into()
    }
}

impl IntoIterator for Record {
    type Item = Datum;
    type IntoIter = std::vec::IntoIter<Datum>;
    fn into_iter(self) -> Self::IntoIter {
        self.fields.into_iter()
    }
}

impl<'a> IntoIterator for &'a Record {
    type Item = &'a Datum;
    type IntoIter = std::slice::Iter<'a, Datum>;
    fn into_iter(self) -> Self::IntoIter {
        self.fields.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every value of every row pays for a larger `Datum`.
    #[test]
    fn a_stamp_does_not_make_a_datum_larger() {
        assert_eq!(std::mem::size_of::<Record>(), 40);
        assert_eq!(std::mem::size_of::<Datum>(), 48);
    }
}
