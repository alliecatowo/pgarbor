//! Compact, self-describing, zero-dependency binary `serde` codec (`FORMAT_V3` / `PB1`).
//!
//! Wire format: see `contracts/amendments/catalog-binary-persist.md`.
//! All lengths, counts, varints, UTF-8, key references, and nesting depths are strictly
//! validated with zero panics, zero `unsafe`, and zero `unwrap()` calls.
use std::fmt;

use serde::de;
use serde::ser::{
    self, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple, SerializeTupleStruct,
    SerializeTupleVariant,
};
use serde::Serialize;

#[path = "pb1_de.rs"]
mod decode;
pub use decode::from_slice;

/// Magic prefix identifying `PB1` Space-1 catalog rows (`FORMAT_V3`).
pub const PB1_MAGIC: &[u8; 4] = b"\x00PB1";
/// Leading byte of `PB1_MAGIC` (distinct from `FORMAT_V1 = 1`, `FORMAT_V2 = 2`, and legacy `b'{'`).
pub const FORMAT_V3_PREFIX: u8 = 0;
/// Envelope flag: an `ObjectVersions` header immediately follows the flags byte.
pub const FLAG_HAS_VERSIONS: u8 = 0x01;

const MAX_DEPTH: usize = 128;
const MAX_KEYS: usize = 65_536;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_COLLECTION: usize = 16 * 1024 * 1024;

// Value tags.
const T_NULL: u8 = 0x00;
const T_FALSE: u8 = 0x01;
const T_TRUE: u8 = 0x02;
const T_U64: u8 = 0x03;
const T_I64: u8 = 0x04;
const T_F32: u8 = 0x05;
const T_F64: u8 = 0x06;
const T_CHAR: u8 = 0x07;
const T_STR: u8 = 0x08;
const T_BYTES: u8 = 0x09;
const T_SOME: u8 = 0x0A;
const T_SEQ: u8 = 0x0B;
const T_MAP: u8 = 0x0C;
const T_SEQ_OPEN: u8 = 0x0D;
const T_MAP_OPEN: u8 = 0x0E;
const T_END: u8 = 0x0F;
const T_KEY_DEF: u8 = 0x10;
const T_KEY_REF: u8 = 0x11;
const T_SMALL_UINT: u8 = 0x20; // 0x20..=0x2F -> 0..=15
const T_SMALL_UINT_END: u8 = 0x2F;
const T_SMALL_SEQ: u8 = 0x30; // 0x30..=0x3F -> 0..=15
const T_SMALL_SEQ_END: u8 = 0x3F;
const T_SMALL_MAP: u8 = 0x40; // 0x40..=0x4F -> 0..=15
const T_SMALL_MAP_END: u8 = 0x4F;
const T_SHORT_STR: u8 = 0x50; // 0x50..=0x6F -> len 0..=31
const T_SHORT_STR_END: u8 = 0x6F;
const T_SHORT_KEY_DEF: u8 = 0x70; // 0x70..=0x8F -> len 0..=31
const T_SHORT_KEY_DEF_END: u8 = 0x8F;
const T_SMALL_KEY_REF: u8 = 0x90; // 0x90..=0xFF -> id 0..=111

/// Codec error returned by the `PB1` serializer and deserializer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl ser::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

impl de::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

/// Encode `value` into `out` as raw `PB1` payload (without the envelope header).
pub fn to_vec_into<T: Serialize>(out: &mut Vec<u8>, value: &T) -> Result<(), Error> {
    let mut ser = Serializer { out, keys: Vec::with_capacity(32) };
    value.serialize(&mut ser)
}

/// Encode `value` as raw `PB1` payload (without the envelope header).
pub fn to_vec<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(64);
    to_vec_into(&mut out, value)?;
    Ok(out)
}

#[inline]
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
fn zigzag_decode(z: u64) -> i64 {
    ((z >> 1) as i64) ^ (-((z & 1) as i64))
}

struct Serializer<'b> {
    out: &'b mut Vec<u8>,
    keys: Vec<&'static str>,
}

impl Serializer<'_> {
    #[inline]
    fn write_u64(&mut self, v: u64) {
        if v <= 15 {
            self.out.push(T_SMALL_UINT + v as u8);
        } else {
            self.out.push(T_U64);
            put_varint(self.out, v);
        }
    }

    #[inline]
    fn write_str_bytes(&mut self, s: &str) {
        let b = s.as_bytes();
        if b.len() <= 31 {
            self.out.push(T_SHORT_STR + b.len() as u8);
        } else {
            self.out.push(T_STR);
            put_varint(self.out, b.len() as u64);
        }
        self.out.extend_from_slice(b);
    }

    #[inline]
    fn write_key(&mut self, key: &'static str) {
        if let Some(id) = self.keys.iter().position(|&k| k == key) {
            if id <= 111 {
                self.out.push(T_SMALL_KEY_REF + id as u8);
            } else {
                self.out.push(T_KEY_REF);
                put_varint(self.out, id as u64);
            }
            return;
        }
        if self.keys.len() >= MAX_KEYS {
            self.write_str_bytes(key);
            return;
        }
        let b = key.as_bytes();
        if b.len() <= 31 {
            self.out.push(T_SHORT_KEY_DEF + b.len() as u8);
        } else {
            self.out.push(T_KEY_DEF);
            put_varint(self.out, b.len() as u64);
        }
        self.out.extend_from_slice(b);
        self.keys.push(key);
    }

    #[inline]
    fn write_seq_len(&mut self, len: usize) {
        if len <= 15 {
            self.out.push(T_SMALL_SEQ + len as u8);
        } else {
            self.out.push(T_SEQ);
            put_varint(self.out, len as u64);
        }
    }

    #[inline]
    fn write_map_len(&mut self, len: usize) {
        if len <= 15 {
            self.out.push(T_SMALL_MAP + len as u8);
        } else {
            self.out.push(T_MAP);
            put_varint(self.out, len as u64);
        }
    }
}

struct SeqSer<'a, 'b> {
    ser: &'a mut Serializer<'b>,
    open: bool,
}

struct MapSer<'a, 'b> {
    ser: &'a mut Serializer<'b>,
    open: bool,
}

struct StructSer<'a, 'b> {
    ser: &'a mut Serializer<'b>,
}

impl<'a, 'b> ser::Serializer for &'a mut Serializer<'b> {
    type Ok = ();
    type Error = Error;

    type SerializeSeq = SeqSer<'a, 'b>;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = MapSer<'a, 'b>;
    type SerializeStruct = StructSer<'a, 'b>;
    type SerializeStructVariant = StructSer<'a, 'b>;

    fn serialize_bool(self, v: bool) -> Result<(), Error> {
        self.out.push(if v { T_TRUE } else { T_FALSE });
        Ok(())
    }
    fn serialize_i8(self, v: i8) -> Result<(), Error> {
        self.serialize_i64(i64::from(v))
    }
    fn serialize_i16(self, v: i16) -> Result<(), Error> {
        self.serialize_i64(i64::from(v))
    }
    fn serialize_i32(self, v: i32) -> Result<(), Error> {
        self.serialize_i64(i64::from(v))
    }
    fn serialize_i64(self, v: i64) -> Result<(), Error> {
        self.out.push(T_I64);
        put_varint(self.out, zigzag_encode(v));
        Ok(())
    }
    fn serialize_u8(self, v: u8) -> Result<(), Error> {
        self.write_u64(u64::from(v));
        Ok(())
    }
    fn serialize_u16(self, v: u16) -> Result<(), Error> {
        self.write_u64(u64::from(v));
        Ok(())
    }
    fn serialize_u32(self, v: u32) -> Result<(), Error> {
        self.write_u64(u64::from(v));
        Ok(())
    }
    fn serialize_u64(self, v: u64) -> Result<(), Error> {
        self.write_u64(v);
        Ok(())
    }
    fn serialize_f32(self, v: f32) -> Result<(), Error> {
        self.out.push(T_F32);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn serialize_f64(self, v: f64) -> Result<(), Error> {
        self.out.push(T_F64);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn serialize_char(self, v: char) -> Result<(), Error> {
        self.out.push(T_CHAR);
        put_varint(self.out, u64::from(u32::from(v)));
        Ok(())
    }
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        self.write_str_bytes(v);
        Ok(())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
        self.out.push(T_BYTES);
        put_varint(self.out, v.len() as u64);
        self.out.extend_from_slice(v);
        Ok(())
    }
    fn serialize_none(self) -> Result<(), Error> {
        self.out.push(T_NULL);
        Ok(())
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Error> {
        self.out.push(T_SOME);
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), Error> {
        self.out.push(T_NULL);
        Ok(())
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
        self.out.push(T_NULL);
        Ok(())
    }
    fn serialize_unit_variant(self, _name: &'static str, _idx: u32, variant: &'static str) -> Result<(), Error> {
        self.write_key(variant);
        Ok(())
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(self, _name: &'static str, value: &T) -> Result<(), Error> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _idx: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.out.push(T_SMALL_MAP + 1);
        self.write_key(variant);
        value.serialize(self)
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        let open = match len {
            Some(n) => {
                self.write_seq_len(n);
                false
            }
            None => {
                self.out.push(T_SEQ_OPEN);
                true
            }
        };
        Ok(SeqSer { ser: self, open })
    }
    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Error> {
        self.write_seq_len(len);
        Ok(self)
    }
    fn serialize_tuple_struct(self, _name: &'static str, len: usize) -> Result<Self::SerializeTupleStruct, Error> {
        self.write_seq_len(len);
        Ok(self)
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _idx: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        self.out.push(T_SMALL_MAP + 1);
        self.write_key(variant);
        self.write_seq_len(len);
        Ok(self)
    }
    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        let open = match len {
            Some(n) => {
                self.write_map_len(n);
                false
            }
            None => {
                self.out.push(T_MAP_OPEN);
                true
            }
        };
        Ok(MapSer { ser: self, open })
    }
    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self::SerializeStruct, Error> {
        // Open-ended map so `#[serde(skip_serializing_if)]` encodes in a single pass.
        self.out.push(T_MAP_OPEN);
        Ok(StructSer { ser: self })
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _idx: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        self.out.push(T_SMALL_MAP + 1);
        self.write_key(variant);
        self.out.push(T_MAP_OPEN);
        Ok(StructSer { ser: self })
    }
}

impl SerializeSeq for SeqSer<'_, '_> {
    type Ok = ();
    type Error = Error;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.ser)
    }
    fn end(self) -> Result<(), Error> {
        if self.open {
            self.ser.out.push(T_END);
        }
        Ok(())
    }
}

impl SerializeTuple for &mut Serializer<'_> {
    type Ok = ();
    type Error = Error;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl SerializeTupleStruct for &mut Serializer<'_> {
    type Ok = ();
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl SerializeTupleVariant for &mut Serializer<'_> {
    type Ok = ();
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl SerializeMap for MapSer<'_, '_> {
    type Ok = ();
    type Error = Error;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Error> {
        key.serialize(&mut *self.ser)
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.ser)
    }
    fn end(self) -> Result<(), Error> {
        if self.open {
            self.ser.out.push(T_END);
        }
        Ok(())
    }
}

impl SerializeStruct for StructSer<'_, '_> {
    type Ok = ();
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, key: &'static str, value: &T) -> Result<(), Error> {
        self.ser.write_key(key);
        value.serialize(&mut *self.ser)
    }
    fn end(self) -> Result<(), Error> {
        self.ser.out.push(T_END);
        Ok(())
    }
}

impl SerializeStructVariant for StructSer<'_, '_> {
    type Ok = ();
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, key: &'static str, value: &T) -> Result<(), Error> {
        self.ser.write_key(key);
        value.serialize(&mut *self.ser)
    }
    fn end(self) -> Result<(), Error> {
        self.ser.out.push(T_END);
        Ok(())
    }
}

