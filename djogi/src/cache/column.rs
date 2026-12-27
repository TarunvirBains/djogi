//! How a model's columns are written to a cache backend or snapshot.
//!
//! `#[model]` implements [`sassi::wire::WireForm`] by writing the columns one
//! after another, in declaration order. Serde attributes on the model shape its
//! JSON, not this form. The body is Sassi's one postcard encoding; a column
//! whose type cannot use it directly is stored as JSON text inside it, when the
//! field says `#[field(cache_json)]`.

use crate::{Range, RangeBound};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use std::fmt;

/// A column type that can be written to a cache backend or snapshot as it is.
///
/// Djogi implements it for the column types it owns or maps itself, for
/// [`DjogiEnum`](crate::DjogiEnum) enums and for [`primary_key!`](crate::primary_key)
/// types. Any other column needs `#[field(cache_json)]`.
#[diagnostic::on_unimplemented(
    message = "a `{Self}` column cannot be written to a cache backend or snapshot as it is",
    label = "needs `#[field(cache_json)]`",
    note = "add `#[field(cache_json)]` to store the column as JSON text; reading it back parses that text",
    note = "the in-process cache is not affected and needs no attribute"
)]
pub trait CacheColumn: Sized {
    /// Identifies the bytes [`write_cache`](Self::write_cache) produces and
    /// what they mean. A type that changes either must change this.
    const SHAPE: u64;

    /// Write the value.
    fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error>;

    /// Read what [`write_cache`](Self::write_cache) wrote.
    fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error>;
}

/// FNV-1a over `text`, continuing from `seed`.
pub const fn shape(seed: u64, text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut hash = seed;
    let mut at = 0;
    while at < bytes.len() {
        hash = (hash ^ bytes[at] as u64).wrapping_mul(0x0000_0100_0000_01b3);
        at += 1;
    }
    // A terminator, so `("ab", "c")` and `("a", "bc")` differ.
    (hash ^ 0xff).wrapping_mul(0x0000_0100_0000_01b3)
}

/// Continue `seed` with another shape.
pub const fn nested(seed: u64, inner: u64) -> u64 {
    let bytes = inner.to_le_bytes();
    let mut hash = seed;
    let mut at = 0;
    while at < bytes.len() {
        hash = (hash ^ bytes[at] as u64).wrapping_mul(0x0000_0100_0000_01b3);
        at += 1;
    }
    hash
}

/// The starting value for [`shape`].
pub const SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// Writes a column through [`CacheColumn`].
pub struct Stored<'a, T>(pub &'a T);

impl<T: CacheColumn> Serialize for Stored<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.write_cache(serializer)
    }
}

/// Reads a column through [`CacheColumn`].
pub struct Loaded<T>(pub T);

impl<'de, T: CacheColumn> Deserialize<'de> for Loaded<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::read_cache(deserializer).map(Self)
    }
}

/// Writes a value as JSON text.
pub struct StoredJson<'a, T>(pub &'a T);

impl<T: Serialize> Serialize for StoredJson<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&serde_json::to_string(self.0).map_err(ser::Error::custom)?)
    }
}

/// Reads a value [`StoredJson`] wrote.
pub struct LoadedJson<T>(pub T);

impl<'de, T: de::DeserializeOwned> Deserialize<'de> for LoadedJson<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Text<T>(std::marker::PhantomData<T>);

        impl<T: de::DeserializeOwned> de::Visitor<'_> for Text<T> {
            type Value = T;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON text")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<T, E> {
                serde_json::from_str(text).map_err(E::custom)
            }
        }

        deserializer
            .deserialize_str(Text(std::marker::PhantomData))
            .map(Self)
    }
}

/// The next column of a stored row.
pub fn next<'de, V: Deserialize<'de>, A: de::SeqAccess<'de>>(
    columns: &mut A,
) -> Result<V, A::Error> {
    columns
        .next_element()?
        .ok_or_else(|| de::Error::custom("a cached row ends before its last column"))
}

/// Column types whose serde form postcard reads back exactly.
macro_rules! as_serde {
    ($($(#[$attr:meta])* $ty:ty => $label:literal),* $(,)?) => {$(
        $(#[$attr])*
        impl CacheColumn for $ty {
            const SHAPE: u64 = shape(SEED, $label);

            fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.serialize(serializer)
            }

            fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Self::deserialize(deserializer)
            }
        }
    )*};
}

as_serde! {
    bool => "bool",
    i8 => "i8",
    i16 => "i16",
    i32 => "i32",
    i64 => "i64",
    u8 => "u8",
    u16 => "u16",
    u32 => "u32",
    u64 => "u64",
    f32 => "f32",
    f64 => "f64",
    String => "text",
    time::OffsetDateTime => "timestamptz",
    time::PrimitiveDateTime => "timestamp",
    time::Date => "date",
    uuid::Uuid => "uuid",
    std::net::IpAddr => "inet",
    crate::types::HeerId => "heerid",
    crate::types::HeerIdDesc => "heerid_desc",
    crate::types::RanjId => "ranjid",
    crate::types::RanjIdDesc => "ranjid_desc",
    crate::types::Interval => "interval",
    crate::fts::TsVector => "tsvector",
    #[cfg(feature = "network")]
    crate::types::MacAddr => "macaddr",
    #[cfg(feature = "network")]
    crate::types::CidrAddr => "cidr",
    #[cfg(feature = "spatial")]
    crate::geo::GeoPoint => "point",
    #[cfg(feature = "spatial")]
    crate::geo::LineString => "linestring",
    #[cfg(feature = "spatial")]
    crate::geo::Polygon => "polygon",
    #[cfg(feature = "spatial")]
    crate::geo::MultiPoint => "multipoint",
    #[cfg(feature = "spatial")]
    crate::geo::MultiPolygon => "multipolygon",
}

/// The sixteen bytes `Decimal` is made of. Its serde form asks the format what
/// comes next, which postcard cannot answer.
impl CacheColumn for rust_decimal::Decimal {
    const SHAPE: u64 = shape(SEED, "decimal");

    fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        rust_decimal::Decimal::serialize(self).serialize(serializer)
    }

    fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = <[u8; 16]>::deserialize(deserializer)?;
        // `Decimal::deserialize` drops what does not belong there and scales
        // the value down: check first. Byte 2 is the scale, byte 3 the sign.
        let [0, 0, scale, 0 | 0x80, ..] = bytes else {
            return Err(de::Error::custom("not a cached decimal"));
        };
        if u32::from(scale) > rust_decimal::Decimal::MAX_SCALE {
            return Err(de::Error::custom("a cached decimal has an invalid scale"));
        }
        Ok(rust_decimal::Decimal::deserialize(bytes))
    }
}

/// Its serde form is a JSON document. `JSahibON` writes each value with its kind,
/// so postcard can read it back.
impl CacheColumn for crate::jsonb::MirJzSON {
    const SHAPE: u64 = shape(SEED, "mirjzson");

    fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_jsahibon().serialize(serializer)
    }

    fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        sassi::JSahibON::deserialize(deserializer).map(Self::from)
    }
}

impl<T: CacheColumn> CacheColumn for Option<T> {
    const SHAPE: u64 = nested(shape(SEED, "nullable"), T::SHAPE);

    fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().map(Stored).serialize(serializer)
    }

    fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Option::<Loaded<T>>::deserialize(deserializer)?.map(|value| value.0))
    }
}

impl<T: CacheColumn> CacheColumn for Vec<T> {
    const SHAPE: u64 = nested(shape(SEED, "array"), T::SHAPE);

    fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter().map(Stored))
    }

    fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let values = Vec::<Loaded<T>>::deserialize(deserializer)?;
        Ok(values.into_iter().map(|value| value.0).collect())
    }
}

impl<T: CacheColumn> CacheColumn for crate::Tracked<T> {
    const SHAPE: u64 = T::SHAPE;

    fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (**self).write_cache(serializer)
    }

    fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::read_cache(deserializer).map(Self::new)
    }
}

fn map_bound<T, U>(bound: RangeBound<T>, f: impl FnOnce(T) -> U) -> RangeBound<U> {
    match bound {
        RangeBound::Inclusive(value) => RangeBound::Inclusive(f(value)),
        RangeBound::Exclusive(value) => RangeBound::Exclusive(f(value)),
        RangeBound::Unbounded => RangeBound::Unbounded,
    }
}

impl<T: CacheColumn> CacheColumn for Range<T> {
    const SHAPE: u64 = nested(shape(SEED, "range"), T::SHAPE);

    fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let stored = if self.is_empty() {
            Range::empty()
        } else {
            Range::new(
                map_bound(self.lower().as_ref(), Stored),
                map_bound(self.upper().as_ref(), Stored),
            )
        };
        stored.serialize(serializer)
    }

    fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (lower, upper, empty) = Range::<Loaded<T>>::deserialize(deserializer)?.into_parts();
        Ok(if empty {
            Range::empty()
        } else {
            Range::new(
                map_bound(lower, |bound| bound.0),
                map_bound(upper, |bound| bound.0),
            )
        })
    }
}

macro_rules! as_key {
    ($($ty:ident => $label:literal),*) => {$(
        impl<T: crate::model::Model> CacheColumn for crate::$ty<T>
        where
            T::Pk: CacheColumn,
        {
            const SHAPE: u64 = nested(shape(SEED, $label), T::Pk::SHAPE);

            fn write_cache<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.key().write_cache(serializer)
            }

            fn read_cache<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                T::Pk::read_cache(deserializer).map(Self::new)
            }
        }
    )*};
}
as_key!(ForeignKey => "foreign_key", OneToOneField => "one_to_one");
