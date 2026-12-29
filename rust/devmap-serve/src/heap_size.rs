//! How many bytes of heap a value holds, read off its [`Serialize`]
//! implementation.
//!
//! The warm workspace state is some hundred types across four crates, and the
//! resolver's fields are private to its own. A hand-kept sum of the big ones
//! went stale: it counted the rows and none of the text in them, so a state of
//! gigabytes passed a limit of two. Walking the derived `Serialize` reaches
//! every field a type has today and every field it gains later.
//!
//! What the walk cannot see is a field marked `#[serde(skip)]`, the unused
//! capacity of a collection, and that two values share an `Arc`.
//! [`SLACK_PERCENT`] covers the second. The resolver's rows share most of what
//! they hold, so [`crate::resolution_size`] counts those.
//! `tests/warm_state_limit_counts_real_memory.rs` holds the total to what the
//! allocator hands back when the state is dropped.

use std::fmt::Display;

use serde::{ser, Serialize};

/// Bytes an allocator spends per block besides the bytes asked for, and the
/// step it rounds a block up to. glibc and macOS both work in steps of 16.
const BLOCK_OVERHEAD: usize = 8;
const BLOCK_STEP: usize = 16;
/// Inline size of a `Vec`, `String`, `BTreeMap`, or an `Option` of one.
const COLLECTION_HEADER: usize = 24;
/// Entries of a map or a sequence take this much of what full ones would: a
/// `Vec` grows by doubling, and a B-tree node is between half full and full.
const SLACK_PERCENT: usize = 125;

/// Heap bytes held by `value`, not counting `value`'s own inline size.
///
/// `usize::MAX` if the walk failed, so that a state whose size is unknown is
/// over every limit and never under one.
pub fn heap_bytes<T: Serialize + ?Sized>(value: &T) -> usize {
    value
        .serialize(Meter)
        .map_or(usize::MAX, |measured| measured.heap)
}

/// One allocator block for `bytes` of content; nothing for an empty one.
pub fn block(bytes: usize) -> usize {
    if bytes == 0 {
        return 0;
    }
    bytes
        .saturating_add(BLOCK_OVERHEAD)
        .div_ceil(BLOCK_STEP)
        .saturating_mul(BLOCK_STEP)
}

/// A block for the entries of a growing collection.
pub fn grown_block(entry_bytes: usize) -> usize {
    block(entry_bytes.saturating_mul(SLACK_PERCENT) / 100)
}

/// What one value takes: `inline` where it stands, `heap` behind it.
#[derive(Debug, Clone, Copy, Default)]
struct Measured {
    inline: usize,
    heap: usize,
}

impl Measured {
    fn inline(inline: usize) -> Self {
        Self { inline, heap: 0 }
    }

    fn add(&mut self, inline: usize, heap: usize) {
        self.inline = self.inline.saturating_add(inline);
        self.heap = self.heap.saturating_add(heap);
    }

    /// `self` summed the entries of a collection: they stand in its block.
    fn into_collection(self) -> Self {
        Self {
            inline: COLLECTION_HEADER,
            heap: self.heap.saturating_add(grown_block(self.inline)),
        }
    }
}

#[derive(Debug)]
struct MeterError;

impl Display for MeterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a value refused to be walked for its size")
    }
}

impl std::error::Error for MeterError {}

impl ser::Error for MeterError {
    fn custom<T: Display>(_: T) -> Self {
        Self
    }
}

type Answer = Result<Measured, MeterError>;

struct Meter;

/// Sums the parts of a compound value.
struct Parts {
    sum: Measured,
    collection: bool,
}

impl Parts {
    fn new(collection: bool) -> Result<Self, MeterError> {
        Ok(Self {
            sum: Measured::default(),
            collection,
        })
    }

    /// An entry of a collection. It arrives as a reference to a reference, so
    /// only its own answer says how large it is where it stands.
    fn entry<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), MeterError> {
        let part = value.serialize(Meter)?;
        self.sum.add(part.inline, part.heap);
        Ok(())
    }

    /// A field of a struct, tuple or variant. It arrives as itself, so its
    /// size includes what an empty `Option` or a small enum variant reserves.
    fn field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), MeterError> {
        let heap = value.serialize(Meter)?.heap;
        self.sum.add(std::mem::size_of_val(value), heap);
        Ok(())
    }

    fn finish(self) -> Answer {
        Ok(if self.collection {
            self.sum.into_collection()
        } else {
            self.sum
        })
    }
}

macro_rules! scalars {
    ($($method:ident: $type:ty),* $(,)?) => {
        $(fn $method(self, _: $type) -> Answer {
            Ok(Measured::inline(std::mem::size_of::<$type>()))
        })*
    };
}

impl ser::Serializer for Meter {
    type Ok = Measured;
    type Error = MeterError;
    type SerializeSeq = Parts;
    type SerializeTuple = Parts;
    type SerializeTupleStruct = Parts;
    type SerializeTupleVariant = Parts;
    type SerializeMap = Parts;
    type SerializeStruct = Parts;
    type SerializeStructVariant = Parts;

    scalars! {
        serialize_bool: bool, serialize_char: char,
        serialize_i8: i8, serialize_i16: i16, serialize_i32: i32, serialize_i64: i64,
        serialize_i128: i128,
        serialize_u8: u8, serialize_u16: u16, serialize_u32: u32, serialize_u64: u64,
        serialize_u128: u128,
        serialize_f32: f32, serialize_f64: f64,
    }

    fn serialize_str(self, value: &str) -> Answer {
        Ok(Measured {
            inline: COLLECTION_HEADER,
            heap: block(value.len()),
        })
    }

    fn serialize_bytes(self, value: &[u8]) -> Answer {
        Ok(Measured {
            inline: COLLECTION_HEADER,
            heap: block(value.len()),
        })
    }

    fn serialize_none(self) -> Answer {
        Ok(Measured::inline(COLLECTION_HEADER))
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Answer {
        value.serialize(Meter)
    }

    fn serialize_unit(self) -> Answer {
        Ok(Measured::default())
    }

    fn serialize_unit_struct(self, _: &'static str) -> Answer {
        Ok(Measured::default())
    }

    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Answer {
        Ok(Measured::inline(1))
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Answer {
        value.serialize(Meter)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        value: &T,
    ) -> Answer {
        value.serialize(Meter)
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Parts, MeterError> {
        Parts::new(true)
    }

    fn serialize_tuple(self, _: usize) -> Result<Parts, MeterError> {
        Parts::new(false)
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Parts, MeterError> {
        Parts::new(false)
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Parts, MeterError> {
        Parts::new(false)
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Parts, MeterError> {
        Parts::new(true)
    }

    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Parts, MeterError> {
        Parts::new(false)
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Parts, MeterError> {
        Parts::new(false)
    }

    fn collect_str<T: Display + ?Sized>(self, value: &T) -> Answer {
        self.serialize_str(&value.to_string())
    }

    /// Types that write themselves differently for people and for machines are
    /// asked for the machine form, which is closer to what they hold.
    fn is_human_readable(&self) -> bool {
        false
    }
}

impl ser::SerializeSeq for Parts {
    type Ok = Measured;
    type Error = MeterError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), MeterError> {
        self.entry(value)
    }
    fn end(self) -> Answer {
        self.finish()
    }
}

impl ser::SerializeMap for Parts {
    type Ok = Measured;
    type Error = MeterError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), MeterError> {
        self.entry(key)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), MeterError> {
        self.entry(value)
    }
    fn end(self) -> Answer {
        self.finish()
    }
}

impl ser::SerializeTuple for Parts {
    type Ok = Measured;
    type Error = MeterError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), MeterError> {
        self.field(value)
    }
    fn end(self) -> Answer {
        self.finish()
    }
}

macro_rules! positional {
    ($($compound:ident),*) => {
        $(impl ser::$compound for Parts {
            type Ok = Measured;
            type Error = MeterError;
            fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), MeterError> {
                self.field(value)
            }
            fn end(self) -> Answer {
                self.finish()
            }
        })*
    };
}
positional!(SerializeTupleStruct, SerializeTupleVariant);

macro_rules! named {
    ($($compound:ident),*) => {
        $(impl ser::$compound for Parts {
            type Ok = Measured;
            type Error = MeterError;
            fn serialize_field<T: Serialize + ?Sized>(
                &mut self,
                _: &'static str,
                value: &T,
            ) -> Result<(), MeterError> {
                self.field(value)
            }
            /// `skip_serializing_if` leaves out an empty value, which still
            /// has its place in the struct. Its type is not given; nearly all
            /// of them are a `Vec`, a `String` or an `Option` of one.
            fn skip_field(&mut self, _: &'static str) -> Result<(), MeterError> {
                self.sum.add(COLLECTION_HEADER, 0);
                Ok(())
            }
            fn end(self) -> Answer {
                self.finish()
            }
        })*
    };
}
named!(SerializeStruct, SerializeStructVariant);

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Serialize)]
    struct Row {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        at: u64,
    }

    #[test]
    fn text_is_counted_and_not_only_the_rows() {
        let rows = |text: usize| -> Vec<Row> {
            (0..100)
                .map(|at| Row {
                    name: "x".repeat(text),
                    note: None,
                    at,
                })
                .collect()
        };
        let (short, long) = (heap_bytes(&rows(8)), heap_bytes(&rows(1_008)));
        assert!(long - short >= 100 * 1_000, "{short} to {long}");
        // The rows themselves: 56 bytes each, whether a field is written or not.
        assert!(short >= 100 * std::mem::size_of::<Row>(), "{short}");
    }

    #[test]
    fn maps_nested_values_and_empty_ones() {
        let nested: BTreeMap<String, Vec<(String, u32)>> =
            [("k".repeat(100), vec![("v".repeat(200), 1)])].into();
        assert!(heap_bytes(&nested) >= 300 + 2 * COLLECTION_HEADER);
        assert_eq!(heap_bytes(&Vec::<String>::new()), 0);
        assert_eq!(heap_bytes(&7_u64), 0);
        assert_eq!(heap_bytes(&None::<String>), 0);
    }

    #[test]
    fn a_value_that_cannot_be_walked_is_over_every_limit() {
        struct Refuses;
        impl Serialize for Refuses {
            fn serialize<S: ser::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(ser::Error::custom("no"))
            }
        }
        assert_eq!(heap_bytes(&vec![Refuses]), usize::MAX);
    }
}
