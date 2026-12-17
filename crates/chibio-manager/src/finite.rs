//! Floats JSON cannot carry (design.md 3.2). MessagePack, inside the stack,
//! carries NaN and infinity; `serde_json` writes them as `null`, which in
//! an [`Entry`](chibio_api::stream::Entry) reads as the removal of its key
//! and elsewhere as a decode error at the other end. So on the tarpc side
//! the manager refuses them with a clear error instead: a reply holding one
//! becomes `Internal`, a client's request holding one `InvalidArgument`
//! (checked by the generated clients before it is sent).

use std::fmt;

use serde::Serialize;
use serde::ser;

/// The first non-finite float in `value`, if any.
pub fn non_finite<T: Serialize + ?Sized>(value: &T) -> Option<f64> {
    match value.serialize(Check) {
        Ok(()) | Err(Found(None)) => None,
        Err(Found(x)) => x,
    }
}

/// The message of the error that refuses `x` in `what` of `method`.
pub fn message(method: &str, what: &str, x: f64) -> String {
    format!("{method}: the {what} holds a non-finite number ({x}), which JSON cannot carry")
}

/// Walks a value; "fails" at its first non-finite float.
struct Check;

/// The non-finite float found; `None`: the value's own `Serialize` failed
/// (not ours to report: the real serialisation reports it).
#[derive(Debug)]
struct Found(Option<f64>);

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "non-finite float {:?}", self.0)
    }
}

impl std::error::Error for Found {}

impl ser::Error for Found {
    fn custom<M: fmt::Display>(_msg: M) -> Self {
        Found(None)
    }
}

fn float(x: f64) -> Result<(), Found> {
    if x.is_finite() { Ok(()) } else { Err(Found(Some(x))) }
}

macro_rules! ok {
    ($($name:ident($t:ty)),* $(,)?) => {
        $( fn $name(self, _v: $t) -> Result<(), Found> { Ok(()) } )*
    };
}

impl ser::Serializer for Check {
    type Ok = ();
    type Error = Found;
    type SerializeSeq = Check;
    type SerializeTuple = Check;
    type SerializeTupleStruct = Check;
    type SerializeTupleVariant = Check;
    type SerializeMap = Check;
    type SerializeStruct = Check;
    type SerializeStructVariant = Check;

    ok!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_i128(i128),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_u128(u128),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
    );

    fn serialize_f32(self, v: f32) -> Result<(), Found> {
        float(f64::from(v))
    }
    fn serialize_f64(self, v: f64) -> Result<(), Found> {
        float(v)
    }
    fn serialize_none(self) -> Result<(), Found> {
        Ok(())
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<(), Found> {
        v.serialize(Check)
    }
    fn serialize_unit(self) -> Result<(), Found> {
        Ok(())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Found> {
        Ok(())
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<(), Found> {
        Ok(())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, v: &T) -> Result<(), Found> {
        v.serialize(Check)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        v: &T,
    ) -> Result<(), Found> {
        v.serialize(Check)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Check, Found> {
        Ok(Check)
    }
    fn serialize_tuple(self, _: usize) -> Result<Check, Found> {
        Ok(Check)
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Check, Found> {
        Ok(Check)
    }
    fn serialize_tuple_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Check, Found> {
        Ok(Check)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Check, Found> {
        Ok(Check)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Check, Found> {
        Ok(Check)
    }
    fn serialize_struct_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Check, Found> {
        Ok(Check)
    }
}

macro_rules! compound {
    ($($tr:ident :: $m:ident $(($key:ident))?),* $(,)?) => {
        $(
            impl ser::$tr for Check {
                type Ok = ();
                type Error = Found;
                fn $m<T: Serialize + ?Sized>(&mut self, $($key: &'static str,)? v: &T) -> Result<(), Found> {
                    $(let _ = $key;)?
                    v.serialize(Check)
                }
                fn end(self) -> Result<(), Found> {
                    Ok(())
                }
            }
        )*
    };
}

compound!(
    SerializeSeq::serialize_element,
    SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field,
    SerializeTupleVariant::serialize_field,
    SerializeStruct::serialize_field(key),
    SerializeStructVariant::serialize_field(key),
);

impl ser::SerializeMap for Check {
    type Ok = ();
    type Error = Found;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, k: &T) -> Result<(), Found> {
        k.serialize(Check)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Found> {
        v.serialize(Check)
    }
    fn end(self) -> Result<(), Found> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chibio_api::stream::PlainValue;

    use super::*;

    #[test]
    fn finds_nested_non_finite_floats() {
        assert_eq!(non_finite(&1.5f64), None);
        assert!(non_finite(&f64::NAN).is_some_and(f64::is_nan));
        assert_eq!(non_finite(&Some(vec![1.0, f64::INFINITY])), Some(f64::INFINITY));
        let m = BTreeMap::from([("a".to_string(), PlainValue::Array(vec![PlainValue::Float(f64::NEG_INFINITY)]))]);
        assert_eq!(non_finite(&PlainValue::Map(m)), Some(f64::NEG_INFINITY));
        assert_eq!(non_finite(&("x", 3u8, Some(2.0f32))), None);
        assert_eq!(non_finite(&("x", f32::NAN)).map(f64::is_nan), Some(true));
    }
}
