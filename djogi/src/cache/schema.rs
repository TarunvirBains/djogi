//! Schemas of the documents stored by `#[field(cache_json)]`.

use sassi::wire::{Itself, schema};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, LinkedList, VecDeque};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, Mutex, RwLock, atomic};

/// Identifies the JSON form of a type inside a `#[field(cache_json)]` column.
///
/// The schema stored with every cached row is composed from this constant of
/// each document type, at compile time. When a document type changes, at any
/// depth, rows cached before are rejected and read from the database again,
/// instead of being read as other values.
///
/// Djogi implements it for the column types it knows, for the types of the
/// standard library that serde can write and read back, for [`Jsonb`](crate::Jsonb) and `serde_json::Value`, for
/// [`DjogiEnum`](crate::DjogiEnum) enums and for
/// [`primary_key!`](crate::primary_key!) types. Derive it for the structs and
/// enums a document is made of:
///
/// ```
/// use djogi::cache::CacheSchema;
/// use djogi::jsonb::Jsonb;
/// use djogi::prelude::*;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
/// pub struct Engine {
///     pub cylinders: i32,
/// }
///
/// #[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
/// pub struct Specs {
///     pub engine: Engine,
///     pub colours: Vec<String>,
/// }
///
/// #[model(table = "vehicles", serialize)]
/// #[derive(Clone, Debug, Deserialize)]
/// pub struct Vehicle {
///     #[field(cache_json)]
///     pub specs: Jsonb<Specs>,
/// }
///
/// let pool = djogi::cache::Punnu::<Vehicle>::builder().build();
/// assert!(pool.export_entries_postcard().is_ok());
/// ```
///
/// Every serde attribute is part of the schema. A field whose type belongs to
/// another crate, or that has `serde(with)`, needs
/// `#[cache_schema(version = "1")]`. Djogi cannot look into either: change the
/// version whenever that type or that code writes other JSON.
///
/// When many fields use the same type of another crate, wrap it once and give the
/// wrapper its schema by hand:
///
/// ```
/// # mod palette { #[derive(serde::Serialize, serde::Deserialize)] pub struct Rgb(pub u8, pub u8, pub u8); }
/// use djogi::cache::{CacheSchema, schema};
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize)]
/// #[serde(transparent)]
/// struct Colour(palette::Rgb);
///
/// impl CacheSchema for Colour {
///     // Change the number when `palette` writes a colour differently.
///     const SCHEMA: u64 = schema("palette::Rgb 1", &[]);
/// }
/// # fn main() {}
/// ```
///
/// A type may contain itself. A version on a field is needed when it contains
/// itself with other type arguments, and on one of the fields when two types
/// contain each other. The compiler reports the second case as "overflow
/// evaluating the requirement `...: CacheSchema`". A type that names itself by a
/// path or an alias, such as `Option<Box<self::Node>>` inside `Node`, fails the
/// same way: write the plain name or `Self`, or add a version.
///
/// A version on a field is also needed when its type names the struct or enum it
/// belongs to as an argument of a type with a trait bound, such as
/// `parent: Id<Node>` in `Node` with `struct Id<T: Entity>`, or in a projection
/// such as `<Node as Entity>::K`. The derive puts a stand-in where the type names
/// itself, and the stand-in implements none of your traits. This applies to types
/// that are never stored too. The compiler reports it as "the trait bound
/// `djogi::cache::column::Itself<...>: Entity` is not satisfied".
///
/// A version where it would be ignored is an error: on a type, a variant or a
/// model's column, on a field that is not stored, and on the fields of a type
/// with `into` and `from`.
///
/// This is separate from [`JsonbSchema`](crate::JsonbSchema), which provides typed
/// paths for queries.
#[diagnostic::on_unimplemented(
    message = "a change of the JSON form of `{Self}` would go unnoticed: it has no `CacheSchema`",
    label = "needs `CacheSchema`, or a version on the field",
    note = "derive it for a type of your own: `#[derive(djogi::cache::CacheSchema)]`",
    note = "for a type of another crate add `#[cache_schema(version = \"1\")]` to the field, and change the version when that type writes other JSON"
)]
pub trait CacheSchema {
    /// Fingerprint of the JSON form and its meaning.
    const SCHEMA: u64;
}

impl<const NAME: u64> CacheSchema for Itself<NAME> {
    const SCHEMA: u64 = schema("itself", &[NAME]);
}

macro_rules! leaf {
    ($($ty:ty => $name:literal),* $(,)?) => {$(
        impl CacheSchema for $ty {
            const SCHEMA: u64 = schema($name, &[]);
        }
    )*};
}

leaf! {
    () => "unit",
    char => "char",
    str => "text",
    i128 => "i128",
    isize => "isize",
    u128 => "u128",
    usize => "usize",
    std::num::NonZeroI8 => "nonzero i8",
    std::num::NonZeroI16 => "nonzero i16",
    std::num::NonZeroI32 => "nonzero i32",
    std::num::NonZeroI64 => "nonzero i64",
    std::num::NonZeroI128 => "nonzero i128",
    std::num::NonZeroIsize => "nonzero isize",
    std::num::NonZeroU8 => "nonzero u8",
    std::num::NonZeroU16 => "nonzero u16",
    std::num::NonZeroU32 => "nonzero u32",
    std::num::NonZeroU64 => "nonzero u64",
    std::num::NonZeroU128 => "nonzero u128",
    std::num::NonZeroUsize => "nonzero usize",
    std::ffi::CStr => "c string",
    std::ffi::CString => "c string",
    std::ffi::OsStr => "os string",
    std::ffi::OsString => "os string",
    std::path::Path => "path",
    std::path::PathBuf => "path",
    std::net::Ipv4Addr => "ipv4",
    std::net::Ipv6Addr => "ipv6",
    std::net::SocketAddr => "socket",
    std::net::SocketAddrV4 => "socket v4",
    std::net::SocketAddrV6 => "socket v6",
    std::time::Duration => "duration",
    std::time::SystemTime => "system time",
    time::Duration => "signed duration",
    time::Month => "month",
    time::Time => "time",
    time::UtcOffset => "utc offset",
    time::Weekday => "weekday",
    serde_json::Value => "json value",
    serde_json::Number => "json number",
    serde_json::Map<String, serde_json::Value> => "json object",
    sassi::JSahibON => "jsahibon",
}

macro_rules! container {
    ($($ty:ty => $name:literal),* $(,)?) => {$(
        impl<T: CacheSchema> CacheSchema for $ty {
            const SCHEMA: u64 = schema($name, &[T::SCHEMA]);
        }
    )*};
}

container! {
    crate::Jsonb<T> => "document",
    crate::Range<T> => "range",
    crate::RangeBound<T> => "range bound",
    Option<T> => "nullable",
    [T] => "array",
    Vec<T> => "array",
    VecDeque<T> => "array",
    LinkedList<T> => "array",
    BTreeSet<T> => "set",
    BinaryHeap<T> => "heap",
    PhantomData<T> => "phantom",
    std::cmp::Reverse<T> => "reverse",
    std::num::Wrapping<T> => "wrapping",
    std::num::Saturating<T> => "saturating",
    std::ops::Bound<T> => "bound",
    std::ops::Range<T> => "std range",
    std::ops::RangeFrom<T> => "std range from",
    std::ops::RangeInclusive<T> => "std range inclusive",
    std::ops::RangeTo<T> => "std range to",
}

impl<T: CacheSchema, S> CacheSchema for HashSet<T, S> {
    const SCHEMA: u64 = schema("set", &[T::SCHEMA]);
}

impl<K: CacheSchema, V: CacheSchema> CacheSchema for BTreeMap<K, V> {
    const SCHEMA: u64 = schema("map", &[K::SCHEMA, V::SCHEMA]);
}

impl<K: CacheSchema, V: CacheSchema, S> CacheSchema for HashMap<K, V, S> {
    const SCHEMA: u64 = schema("map", &[K::SCHEMA, V::SCHEMA]);
}

impl<T: CacheSchema, E: CacheSchema> CacheSchema for Result<T, E> {
    const SCHEMA: u64 = schema("result", &[T::SCHEMA, E::SCHEMA]);
}

impl<T: CacheSchema, const N: usize> CacheSchema for [T; N] {
    const SCHEMA: u64 = schema("fixed array", &[N as u64, T::SCHEMA]);
}

macro_rules! pointer {
    ($($ty:ty),*) => {$(
        impl<T: CacheSchema + ?Sized> CacheSchema for $ty {
            const SCHEMA: u64 = T::SCHEMA;
        }
    )*};
}

pointer!(
    Box<T>,
    Rc<T>,
    Arc<T>,
    Cell<T>,
    RefCell<T>,
    Mutex<T>,
    RwLock<T>
);

macro_rules! atomic {
    ($($width:literal: $($ty:ident => $inner:ty),*;)*) => {$($(
        #[cfg(target_has_atomic = $width)]
        impl CacheSchema for atomic::$ty {
            const SCHEMA: u64 = <$inner as CacheSchema>::SCHEMA;
        }
    )*)*};
}

atomic! {
    "8": AtomicBool => bool, AtomicI8 => i8, AtomicU8 => u8;
    "16": AtomicI16 => i16, AtomicU16 => u16;
    "32": AtomicI32 => i32, AtomicU32 => u32;
    "64": AtomicI64 => i64, AtomicU64 => u64;
    "ptr": AtomicIsize => isize, AtomicUsize => usize;
}

impl<T: CacheSchema + ToOwned + ?Sized> CacheSchema for Cow<'_, T> {
    const SCHEMA: u64 = T::SCHEMA;
}

impl<T: CacheSchema> CacheSchema for crate::Tracked<T> {
    const SCHEMA: u64 = T::SCHEMA;
}

macro_rules! tuple {
    ($($($name:ident)+;)*) => {$(
        impl<$($name: CacheSchema),+> CacheSchema for ($($name,)+) {
            const SCHEMA: u64 = schema("tuple", &[$($name::SCHEMA),+]);
        }
    )*};
}

tuple! {
    A; A B; A B C; A B C D; A B C D E; A B C D E F; A B C D E F G; A B C D E F G H;
    A B C D E F G H I; A B C D E F G H I J; A B C D E F G H I J K; A B C D E F G H I J K L;
    A B C D E F G H I J K L M; A B C D E F G H I J K L M N; A B C D E F G H I J K L M N O;
    A B C D E F G H I J K L M N O P;
}
