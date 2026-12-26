//! Visit every identifier in a parsed query.
//!
//! A serializer that keeps nothing but the text of each `Identifier`
//! variant it is shown. Serializing reaches every part of a query, so this
//! misses none, and unlike building the serialized tree it copies nothing.

use serde::ser::{self, Serialize};
use std::fmt;

/// Call `found` with the text of every `Identifier` in `value`.
pub(crate) fn visit<T: Serialize + ?Sized>(value: &T, found: &mut dyn FnMut(&str)) {
    // Nothing here fails, and a `Serialize` that did would only end the
    // visit early.
    let _ = value.serialize(Visitor { found, identifier: false });
}

struct Visitor<'a> {
    found: &'a mut dyn FnMut(&str),
    /// Whether what is being visited is what an `Identifier` holds.
    identifier: bool,
}

#[derive(Debug)]
struct Stopped;

impl fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("the visit stopped")
    }
}

impl std::error::Error for Stopped {}

impl ser::Error for Stopped {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Stopped
    }
}

impl<'a> Visitor<'a> {
    fn child<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Stopped> {
        value.serialize(Visitor { found: &mut *self.found, identifier: false })
    }
}

macro_rules! nothing {
    ($($method:ident: $type:ty),*) => {
        $(fn $method(self, _: $type) -> Result<(), Stopped> {
            Ok(())
        })*
    };
}

macro_rules! members {
    ($($trait:ident: $method:ident),*) => {
        $(impl ser::$trait for Visitor<'_> {
            type Ok = ();
            type Error = Stopped;
            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Stopped> {
                self.child(value)
            }
            fn end(self) -> Result<(), Stopped> {
                Ok(())
            }
        })*
    };
}

members!(
    SerializeSeq: serialize_element,
    SerializeTuple: serialize_element,
    SerializeTupleStruct: serialize_field,
    SerializeTupleVariant: serialize_field
);

impl ser::SerializeMap for Visitor<'_> {
    type Ok = ();
    type Error = Stopped;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Stopped> {
        self.child(key)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Stopped> {
        self.child(value)
    }
    fn end(self) -> Result<(), Stopped> {
        Ok(())
    }
}

macro_rules! fields {
    ($($trait:ident),*) => {
        $(impl ser::$trait for Visitor<'_> {
            type Ok = ();
            type Error = Stopped;
            fn serialize_field<T: Serialize + ?Sized>(
                &mut self,
                _: &'static str,
                value: &T,
            ) -> Result<(), Stopped> {
                self.child(value)
            }
            fn end(self) -> Result<(), Stopped> {
                Ok(())
            }
        })*
    };
}

fields!(SerializeStruct, SerializeStructVariant);

impl<'a> ser::Serializer for Visitor<'a> {
    type Ok = ();
    type Error = Stopped;
    type SerializeSeq = Visitor<'a>;
    type SerializeTuple = Visitor<'a>;
    type SerializeTupleStruct = Visitor<'a>;
    type SerializeTupleVariant = Visitor<'a>;
    type SerializeMap = Visitor<'a>;
    type SerializeStruct = Visitor<'a>;
    type SerializeStructVariant = Visitor<'a>;

    nothing!(
        serialize_bool: bool,
        serialize_i8: i8,
        serialize_i16: i16,
        serialize_i32: i32,
        serialize_i64: i64,
        serialize_i128: i128,
        serialize_u8: u8,
        serialize_u16: u16,
        serialize_u32: u32,
        serialize_u64: u64,
        serialize_u128: u128,
        serialize_f32: f32,
        serialize_f64: f64,
        serialize_char: char,
        serialize_bytes: &[u8]
    );

    fn serialize_str(self, text: &str) -> Result<(), Stopped> {
        if self.identifier {
            (self.found)(text);
        }
        Ok(())
    }

    fn serialize_none(self) -> Result<(), Stopped> {
        Ok(())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Stopped> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), Stopped> {
        Ok(())
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Stopped> {
        Ok(())
    }

    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<(), Stopped> {
        Ok(())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), Stopped> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Stopped> {
        value.serialize(Visitor { found: self.found, identifier: variant == "Identifier" })
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self, Stopped> {
        Ok(self)
    }

    fn serialize_tuple(self, _: usize) -> Result<Self, Stopped> {
        Ok(self)
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, Stopped> {
        Ok(self)
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self, Stopped> {
        Ok(self)
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self, Stopped> {
        Ok(self)
    }

    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self, Stopped> {
        Ok(self)
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self, Stopped> {
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    /// Every identifier the serialized tree holds, the way parameters were
    /// found before.
    fn from_tree(node: &serde_json::Value, found: &mut Vec<String>) {
        match node {
            serde_json::Value::Object(fields) => {
                if let Some(serde_json::Value::String(name)) = fields.get("Identifier") {
                    found.push(name.clone());
                }
                fields.values().for_each(|value| from_tree(value, found));
            }
            serde_json::Value::Array(items) => items.iter().for_each(|item| from_tree(item, found)),
            _ => {}
        }
    }

    #[test]
    fn finds_what_the_serialized_tree_holds() {
        for text in [
            "orders.where { .id == $a && (.total > $b || .status == \"paid\") }.sort { .id.asc }.limit(3)",
            "orders.where { .id == $a }.select { id, extra: $b + 1, who: .customer.name, \
             near: .items.where { .qty > $c }.count() }",
            "orders.where { .id == $a }.update { total: $b * 2, note: null }",
            "orders.insert { id: $a, tags: [$b, \"x\"], at: { city: $c } }",
            "orders.group_by { .status }.select { status, n: count(.total > $a) }",
        ] {
            let query = crate::parse_oql(text).expect(text);
            let mut expected = Vec::new();
            from_tree(&serde_json::to_value(&query).expect(text), &mut expected);
            let mut found = Vec::new();
            super::visit(&query, &mut |name| found.push(name.to_string()));
            expected.sort();
            found.sort();
            assert!(found.iter().any(|name| name == "$a"), "{text}: {found:?}");
            assert_eq!(found, expected, "{text}");
        }
    }
}
