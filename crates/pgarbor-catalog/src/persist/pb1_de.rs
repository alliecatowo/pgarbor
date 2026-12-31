//! Deserializer half of the `PB1` compact binary `serde` codec (`FORMAT_V3`).
//!
//! All lengths, counts, varints, UTF-8, key references, and nesting depths are strictly
//! validated with zero panics, zero `unsafe`, and zero `unwrap()` calls.
use super::{
    zigzag_decode, Pb1Error, MAX_BYTES, MAX_COLLECTION, MAX_DEPTH, MAX_KEYS, T_BYTES, T_CHAR, T_END, T_F32, T_F64,
    T_FALSE, T_I64, T_KEY_DEF, T_KEY_REF, T_MAP, T_MAP_OPEN, T_NULL, T_SEQ, T_SEQ_OPEN, T_SHORT_KEY_DEF,
    T_SHORT_KEY_DEF_END, T_SHORT_STR, T_SHORT_STR_END, T_SMALL_KEY_REF, T_SMALL_MAP, T_SMALL_MAP_END, T_SMALL_SEQ,
    T_SMALL_SEQ_END, T_SMALL_UINT, T_SMALL_UINT_END, T_SOME, T_STR, T_TRUE, T_U64,
};
use serde::de::{self, DeserializeSeed, EnumAccess, IgnoredAny, MapAccess, SeqAccess, VariantAccess, Visitor};
use serde::Deserialize;

/// Decode a `T` from a raw `PB1` payload (without the envelope header), rejecting trailing bytes.
pub fn from_slice<'de, T: Deserialize<'de>>(bytes: &'de [u8]) -> Result<T, Pb1Error> {
    let mut de = Deserializer { input: bytes, keys: Vec::with_capacity(32), depth: 0 };
    let value = T::deserialize(&mut de)?;
    if !de.input.is_empty() {
        return Err(Pb1Error(format!("trailing bytes in pb1 value: {} remaining", de.input.len())));
    }
    Ok(value)
}

struct Deserializer<'de> {
    input: &'de [u8],
    keys: Vec<&'de str>,
    depth: usize,
}

impl<'de> Deserializer<'de> {
    #[inline]
    fn peek(&self) -> Result<u8, Pb1Error> {
        self.input.first().copied().ok_or_else(|| Pb1Error("unexpected end of pb1 input".into()))
    }

    #[inline]
    fn take_byte(&mut self) -> Result<u8, Pb1Error> {
        let (first, rest) = self.input.split_first().ok_or_else(|| Pb1Error("unexpected end of pb1 input".into()))?;
        self.input = rest;
        Ok(*first)
    }

    #[inline]
    fn take_bytes(&mut self, len: usize) -> Result<&'de [u8], Pb1Error> {
        let (head, tail) = self
            .input
            .split_at_checked(len)
            .ok_or_else(|| Pb1Error(format!("truncated pb1 input: need {len} bytes, have {}", self.input.len())))?;
        self.input = tail;
        Ok(head)
    }

    #[inline]
    fn take_varint(&mut self) -> Result<u64, Pb1Error> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.take_byte()?;
            if shift == 63 && b > 1 {
                return Err(Pb1Error("pb1 varint overflow".into()));
            }
            out |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
            if shift >= 70 {
                return Err(Pb1Error("pb1 varint too long".into()));
            }
        }
    }

    #[inline]
    fn take_len(&mut self, max: usize) -> Result<usize, Pb1Error> {
        let raw = self.take_varint()?;
        let len = usize::try_from(raw).map_err(|_| Pb1Error("pb1 length overflows usize".into()))?;
        if len > max || len > self.input.len() {
            return Err(Pb1Error(format!("pb1 length {len} exceeds bound (remaining {})", self.input.len())));
        }
        Ok(len)
    }

    #[inline]
    fn enter(&mut self) -> Result<(), Pb1Error> {
        if self.depth >= MAX_DEPTH {
            return Err(Pb1Error("pb1 nesting depth limit exceeded".into()));
        }
        self.depth += 1;
        Ok(())
    }

    #[inline]
    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn take_utf8(&mut self, len: usize) -> Result<&'de str, Pb1Error> {
        let bytes = self.take_bytes(len)?;
        std::str::from_utf8(bytes).map_err(|e| Pb1Error(format!("invalid utf-8 in pb1 string: {e}")))
    }

    fn take_key_index(&mut self, tag: u8) -> Result<usize, Pb1Error> {
        match tag {
            T_SHORT_KEY_DEF..=T_SHORT_KEY_DEF_END => {
                let s = self.take_utf8((tag - T_SHORT_KEY_DEF) as usize)?;
                self.intern_key(s)
            }
            T_KEY_DEF => {
                let len = self.take_len(MAX_BYTES)?;
                let s = self.take_utf8(len)?;
                self.intern_key(s)
            }
            T_SMALL_KEY_REF..=u8::MAX => {
                let id = (tag - T_SMALL_KEY_REF) as usize;
                self.check_key(id)
            }
            T_KEY_REF => {
                let id = usize::try_from(self.take_varint()?).map_err(|_| Pb1Error("pb1 key id overflow".into()))?;
                self.check_key(id)
            }
            _ => Err(Pb1Error(format!("expected pb1 key tag, got 0x{tag:02x}"))),
        }
    }

    fn intern_key(&mut self, s: &'de str) -> Result<usize, Pb1Error> {
        if self.keys.len() >= MAX_KEYS {
            return Err(Pb1Error("pb1 key table limit exceeded".into()));
        }
        let id = self.keys.len();
        self.keys.push(s);
        Ok(id)
    }

    fn check_key(&self, id: usize) -> Result<usize, Pb1Error> {
        if id >= self.keys.len() {
            return Err(Pb1Error(format!("invalid pb1 key reference {id} (table len {})", self.keys.len())));
        }
        Ok(id)
    }

    fn visit_str_or_key<V: Visitor<'de>>(&mut self, tag: u8, visitor: V) -> Result<V::Value, Pb1Error> {
        match tag {
            T_SHORT_STR..=T_SHORT_STR_END => {
                let s = self.take_utf8((tag - T_SHORT_STR) as usize)?;
                visitor.visit_borrowed_str(s)
            }
            T_STR => {
                let len = self.take_len(MAX_BYTES)?;
                let s = self.take_utf8(len)?;
                visitor.visit_borrowed_str(s)
            }
            T_SHORT_KEY_DEF..=T_SHORT_KEY_DEF_END | T_KEY_DEF | T_SMALL_KEY_REF..=u8::MAX | T_KEY_REF => {
                let id = self.take_key_index(tag)?;
                let s = *self.keys.get(id).ok_or_else(|| Pb1Error("invalid pb1 key index".into()))?;
                visitor.visit_borrowed_str(s)
            }
            _ => Err(Pb1Error(format!("expected pb1 string, got tag 0x{tag:02x}"))),
        }
    }

    fn take_u64_value(&mut self, tag: u8) -> Result<u64, Pb1Error> {
        match tag {
            T_SMALL_UINT..=T_SMALL_UINT_END => Ok(u64::from(tag - T_SMALL_UINT)),
            T_U64 => self.take_varint(),
            T_I64 => {
                let v = zigzag_decode(self.take_varint()?);
                u64::try_from(v).map_err(|_| Pb1Error(format!("negative pb1 integer {v} for unsigned field")))
            }
            _ => Err(Pb1Error(format!("expected pb1 unsigned int, got tag 0x{tag:02x}"))),
        }
    }

    fn take_i64_value(&mut self, tag: u8) -> Result<i64, Pb1Error> {
        match tag {
            T_I64 => Ok(zigzag_decode(self.take_varint()?)),
            T_SMALL_UINT..=T_SMALL_UINT_END => Ok(i64::from(tag - T_SMALL_UINT)),
            T_U64 => {
                let u = self.take_varint()?;
                i64::try_from(u).map_err(|_| Pb1Error(format!("pb1 integer {u} overflows i64")))
            }
            _ => Err(Pb1Error(format!("expected pb1 signed int, got tag 0x{tag:02x}"))),
        }
    }

    fn take_seq_header(&mut self, tag: u8) -> Result<Option<usize>, Pb1Error> {
        match tag {
            T_SMALL_SEQ..=T_SMALL_SEQ_END => Ok(Some((tag - T_SMALL_SEQ) as usize)),
            T_SEQ => Ok(Some(self.take_len(MAX_COLLECTION)?)),
            T_SEQ_OPEN => Ok(None),
            _ => Err(Pb1Error(format!("expected pb1 sequence, got tag 0x{tag:02x}"))),
        }
    }

    fn take_map_header(&mut self, tag: u8) -> Result<Option<usize>, Pb1Error> {
        match tag {
            T_SMALL_MAP..=T_SMALL_MAP_END => Ok(Some((tag - T_SMALL_MAP) as usize)),
            T_MAP => Ok(Some(self.take_len(MAX_COLLECTION)?)),
            T_MAP_OPEN => Ok(None),
            _ => Err(Pb1Error(format!("expected pb1 map, got tag 0x{tag:02x}"))),
        }
    }
}

struct ContainerAccess<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    remaining: Option<usize>,
}

impl<'de> SeqAccess<'de> for ContainerAccess<'_, 'de> {
    type Error = Pb1Error;
    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>, Pb1Error> {
        match self.remaining {
            Some(0) => Ok(None),
            Some(n) => {
                self.remaining = Some(n - 1);
                seed.deserialize(&mut *self.de).map(Some)
            }
            None => {
                if self.de.peek()? == T_END {
                    self.de.take_byte()?;
                    return Ok(None);
                }
                seed.deserialize(&mut *self.de).map(Some)
            }
        }
    }
}

impl<'de> MapAccess<'de> for ContainerAccess<'_, 'de> {
    type Error = Pb1Error;
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, Pb1Error> {
        match self.remaining {
            Some(0) => Ok(None),
            Some(n) => {
                self.remaining = Some(n - 1);
                seed.deserialize(&mut *self.de).map(Some)
            }
            None => {
                if self.de.peek()? == T_END {
                    self.de.take_byte()?;
                    return Ok(None);
                }
                seed.deserialize(&mut *self.de).map(Some)
            }
        }
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Pb1Error> {
        seed.deserialize(&mut *self.de)
    }
}

struct UnitVariantAccess<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    tag: u8,
}

impl<'de> EnumAccess<'de> for UnitVariantAccess<'_, 'de> {
    type Error = Pb1Error;
    type Variant = UnitOnlyVariant;
    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self::Variant), Pb1Error> {
        let v = seed.deserialize(KeyOnceDe { de: self.de, tag: self.tag })?;
        Ok((v, UnitOnlyVariant))
    }
}

struct KeyOnceDe<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    tag: u8,
}

impl<'de> de::Deserializer<'de> for KeyOnceDe<'_, 'de> {
    type Error = Pb1Error;
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        self.de.visit_str_or_key(self.tag, visitor)
    }
    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

struct UnitOnlyVariant;

impl<'de> VariantAccess<'de> for UnitOnlyVariant {
    type Error = Pb1Error;
    fn unit_variant(self) -> Result<(), Pb1Error> {
        Ok(())
    }
    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, _seed: T) -> Result<T::Value, Pb1Error> {
        Err(Pb1Error("expected unit variant in pb1 enum".into()))
    }
    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, _visitor: V) -> Result<V::Value, Pb1Error> {
        Err(Pb1Error("expected unit variant in pb1 enum".into()))
    }
    fn struct_variant<V: Visitor<'de>>(self, _fields: &'static [&'static str], _visitor: V) -> Result<V::Value, Pb1Error> {
        Err(Pb1Error("expected unit variant in pb1 enum".into()))
    }
}

struct MapVariantAccess<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    open: bool,
}

impl<'a, 'de> EnumAccess<'de> for MapVariantAccess<'a, 'de> {
    type Error = Pb1Error;
    type Variant = Self;
    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self::Variant), Pb1Error> {
        let v = seed.deserialize(&mut *self.de)?;
        Ok((v, self))
    }
}

impl<'de> MapVariantAccess<'_, 'de> {
    fn finish_open(self) -> Result<(), Pb1Error> {
        if self.open && self.de.take_byte()? != T_END {
            return Err(Pb1Error("expected single-entry map for pb1 enum variant".into()));
        }
        Ok(())
    }
}

impl<'de> VariantAccess<'de> for MapVariantAccess<'_, 'de> {
    type Error = Pb1Error;
    fn unit_variant(self) -> Result<(), Pb1Error> {
        Err(Pb1Error("unexpected payload for pb1 unit variant".into()))
    }
    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Pb1Error> {
        let v = seed.deserialize(&mut *self.de)?;
        self.finish_open()?;
        Ok(v)
    }
    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, Pb1Error> {
        let v = de::Deserializer::deserialize_seq(&mut *self.de, visitor)?;
        self.finish_open()?;
        Ok(v)
    }
    fn struct_variant<V: Visitor<'de>>(self, _fields: &'static [&'static str], visitor: V) -> Result<V::Value, Pb1Error> {
        let v = de::Deserializer::deserialize_map(&mut *self.de, visitor)?;
        self.finish_open()?;
        Ok(v)
    }
}

impl<'de> de::Deserializer<'de> for &mut Deserializer<'de> {
    type Error = Pb1Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        match tag {
            T_NULL => visitor.visit_unit(),
            T_FALSE => visitor.visit_bool(false),
            T_TRUE => visitor.visit_bool(true),
            T_SMALL_UINT..=T_SMALL_UINT_END => visitor.visit_u64(u64::from(tag - T_SMALL_UINT)),
            T_U64 => visitor.visit_u64(self.take_varint()?),
            T_I64 => visitor.visit_i64(zigzag_decode(self.take_varint()?)),
            T_F32 => {
                let b = self.take_bytes(4)?;
                let arr: [u8; 4] = b.try_into().map_err(|_| Pb1Error("truncated pb1 f32".into()))?;
                visitor.visit_f32(f32::from_le_bytes(arr))
            }
            T_F64 => {
                let b = self.take_bytes(8)?;
                let arr: [u8; 8] = b.try_into().map_err(|_| Pb1Error("truncated pb1 f64".into()))?;
                visitor.visit_f64(f64::from_le_bytes(arr))
            }
            T_CHAR => {
                let code = u32::try_from(self.take_varint()?).map_err(|_| Pb1Error("pb1 char out of range".into()))?;
                let c = char::from_u32(code).ok_or_else(|| Pb1Error(format!("invalid pb1 unicode scalar 0x{code:x}")))?;
                visitor.visit_char(c)
            }
            T_SHORT_STR..=T_SHORT_STR_END | T_STR | T_SHORT_KEY_DEF..=T_SHORT_KEY_DEF_END | T_KEY_DEF | T_SMALL_KEY_REF..=u8::MAX | T_KEY_REF => {
                self.visit_str_or_key(tag, visitor)
            }
            T_BYTES => {
                let len = self.take_len(MAX_BYTES)?;
                visitor.visit_borrowed_bytes(self.take_bytes(len)?)
            }
            T_SOME => {
                self.enter()?;
                let r = visitor.visit_some(&mut *self);
                self.leave();
                r
            }
            T_SMALL_SEQ..=T_SMALL_SEQ_END | T_SEQ | T_SEQ_OPEN => {
                let remaining = self.take_seq_header(tag)?;
                self.enter()?;
                let r = visitor.visit_seq(ContainerAccess { de: self, remaining });
                self.leave();
                r
            }
            T_SMALL_MAP..=T_SMALL_MAP_END | T_MAP | T_MAP_OPEN => {
                let remaining = self.take_map_header(tag)?;
                self.enter()?;
                let r = visitor.visit_map(ContainerAccess { de: self, remaining });
                self.leave();
                r
            }
            _ => Err(Pb1Error(format!("unknown or unexpected pb1 tag 0x{tag:02x}"))),
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        match self.take_byte()? {
            T_FALSE => visitor.visit_bool(false),
            T_TRUE => visitor.visit_bool(true),
            t => Err(Pb1Error(format!("expected pb1 bool, got tag 0x{t:02x}"))),
        }
    }
    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        let v = self.take_i64_value(tag)?;
        visitor.visit_i8(i8::try_from(v).map_err(|_| Pb1Error(format!("pb1 integer {v} overflows i8")))?)
    }
    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        let v = self.take_i64_value(tag)?;
        visitor.visit_i16(i16::try_from(v).map_err(|_| Pb1Error(format!("pb1 integer {v} overflows i16")))?)
    }
    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        let v = self.take_i64_value(tag)?;
        visitor.visit_i32(i32::try_from(v).map_err(|_| Pb1Error(format!("pb1 integer {v} overflows i32")))?)
    }
    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        visitor.visit_i64(self.take_i64_value(tag)?)
    }
    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        let v = self.take_u64_value(tag)?;
        visitor.visit_u8(u8::try_from(v).map_err(|_| Pb1Error(format!("pb1 integer {v} overflows u8")))?)
    }
    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        let v = self.take_u64_value(tag)?;
        visitor.visit_u16(u16::try_from(v).map_err(|_| Pb1Error(format!("pb1 integer {v} overflows u16")))?)
    }
    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        let v = self.take_u64_value(tag)?;
        visitor.visit_u32(u32::try_from(v).map_err(|_| Pb1Error(format!("pb1 integer {v} overflows u32")))?)
    }
    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        visitor.visit_u64(self.take_u64_value(tag)?)
    }
    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        match self.take_byte()? {
            T_F32 => {
                let b = self.take_bytes(4)?;
                let arr: [u8; 4] = b.try_into().map_err(|_| Pb1Error("truncated pb1 f32".into()))?;
                visitor.visit_f32(f32::from_le_bytes(arr))
            }
            t => Err(Pb1Error(format!("expected pb1 f32, got tag 0x{t:02x}"))),
        }
    }
    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        match self.take_byte()? {
            T_F64 => {
                let b = self.take_bytes(8)?;
                let arr: [u8; 8] = b.try_into().map_err(|_| Pb1Error("truncated pb1 f64".into()))?;
                visitor.visit_f64(f64::from_le_bytes(arr))
            }
            t => Err(Pb1Error(format!("expected pb1 f64, got tag 0x{t:02x}"))),
        }
    }
    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        match self.take_byte()? {
            T_CHAR => {
                let code = u32::try_from(self.take_varint()?).map_err(|_| Pb1Error("pb1 char out of range".into()))?;
                let c = char::from_u32(code).ok_or_else(|| Pb1Error(format!("invalid pb1 unicode scalar 0x{code:x}")))?;
                visitor.visit_char(c)
            }
            t => Err(Pb1Error(format!("expected pb1 char, got tag 0x{t:02x}"))),
        }
    }
    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        self.visit_str_or_key(tag, visitor)
    }
    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        self.deserialize_str(visitor)
    }
    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        match tag {
            T_BYTES => {
                let len = self.take_len(MAX_BYTES)?;
                visitor.visit_borrowed_bytes(self.take_bytes(len)?)
            }
            T_SMALL_SEQ..=T_SMALL_SEQ_END | T_SEQ | T_SEQ_OPEN => {
                let remaining = self.take_seq_header(tag)?;
                self.enter()?;
                let r = visitor.visit_seq(ContainerAccess { de: self, remaining });
                self.leave();
                r
            }
            t => Err(Pb1Error(format!("expected pb1 bytes, got tag 0x{t:02x}"))),
        }
    }
    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        self.deserialize_bytes(visitor)
    }
    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        match self.peek()? {
            T_NULL => {
                self.take_byte()?;
                visitor.visit_none()
            }
            T_SOME => {
                self.take_byte()?;
                self.enter()?;
                let r = visitor.visit_some(&mut *self);
                self.leave();
                r
            }
            _ => Err(Pb1Error(format!("expected pb1 option tag, got 0x{:02x}", self.peek()?))),
        }
    }
    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        match self.take_byte()? {
            T_NULL => visitor.visit_unit(),
            t => Err(Pb1Error(format!("expected pb1 unit, got tag 0x{t:02x}"))),
        }
    }
    fn deserialize_unit_struct<V: Visitor<'de>>(self, _name: &'static str, visitor: V) -> Result<V::Value, Pb1Error> {
        self.deserialize_unit(visitor)
    }
    fn deserialize_newtype_struct<V: Visitor<'de>>(self, _name: &'static str, visitor: V) -> Result<V::Value, Pb1Error> {
        visitor.visit_newtype_struct(self)
    }
    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        let remaining = self.take_seq_header(tag)?;
        self.enter()?;
        let r = visitor.visit_seq(ContainerAccess { de: self, remaining });
        self.leave();
        r
    }
    fn deserialize_tuple<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, Pb1Error> {
        self.deserialize_seq(visitor)
    }
    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Pb1Error> {
        self.deserialize_seq(visitor)
    }
    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        let remaining = self.take_map_header(tag)?;
        self.enter()?;
        let r = visitor.visit_map(ContainerAccess { de: self, remaining });
        self.leave();
        r
    }
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Pb1Error> {
        self.deserialize_map(visitor)
    }
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Pb1Error> {
        let tag = self.take_byte()?;
        match tag {
            T_SHORT_STR..=T_SHORT_STR_END
            | T_STR
            | T_SHORT_KEY_DEF..=T_SHORT_KEY_DEF_END
            | T_KEY_DEF
            | T_SMALL_KEY_REF..=u8::MAX
            | T_KEY_REF => visitor.visit_enum(UnitVariantAccess { de: self, tag }),
            T_SMALL_MAP..=T_SMALL_MAP_END | T_MAP | T_MAP_OPEN => {
                let open = match self.take_map_header(tag)? {
                    Some(1) => false,
                    Some(n) => return Err(Pb1Error(format!("expected 1-entry map for pb1 enum, got {n}"))),
                    None => true,
                };
                self.enter()?;
                let r = visitor.visit_enum(MapVariantAccess { de: self, open });
                self.leave();
                r
            }
            t => Err(Pb1Error(format!("expected pb1 enum, got tag 0x{t:02x}"))),
        }
    }
    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        self.deserialize_str(visitor)
    }
    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Pb1Error> {
        // Must traverse nested values so any KeyDef inside skipped fields keeps key IDs in sync.
        self.deserialize_any(IgnoredAny)?;
        visitor.visit_unit()
    }
}
