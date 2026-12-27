// `CacheSchema`: a cached row is rejected when a document type stored by
// `#[field(cache_json)]` has changed, at any depth.
//
// No database: the rows are built in memory.

use djogi::cache::CacheSchema;
use djogi::jsonb::Jsonb;
use djogi::prelude::*;
use sassi::wire::{self, WireForm};
use serde::{Deserialize, Serialize};

/// The schema of one version of the document `Doc`, as a column of a model.
macro_rules! schema_with {
    ($($item:item)*) => {{
        $($item)*

        #[model(table = "layout_documents", serialize)]
        #[derive(Clone, Debug, Deserialize)]
        pub struct Row {
            #[field(cache_json)]
            pub doc: Jsonb<Doc>,
        }
        <Row as WireForm>::SCHEMA.unwrap()
    }};
}

macro_rules! document {
    ($(#[$attr:meta])* struct $name:ident $($body:tt)*) => {
        #[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
        $(#[$attr])*
        pub struct $name $($body)*
    };
}

fn assert_all_differ(schemas: &[u64]) {
    for (at, schema) in schemas.iter().enumerate() {
        assert!(!schemas[..at].contains(schema), "number {at}");
    }
}

#[test]
fn a_change_in_a_nested_document_is_seen() {
    assert_all_differ(&[
        schema_with! {
            document! { struct Pair(i32, i64); }
            document! { struct Doc { pairs: Vec<Pair> } }
        },
        schema_with! {
            document! { struct Pair(i64, i32); }
            document! { struct Doc { pairs: Vec<Pair> } }
        },
        schema_with! {
            document! { struct Pair(i64, #[serde(default)] i32); }
            document! { struct Doc { pairs: Vec<Pair> } }
        },
    ]);
}

#[test]
fn a_renamed_field_is_seen() {
    assert_all_differ(&[
        schema_with! { document! { #[serde(default)] struct Doc { limit: i32 } } },
        schema_with! { document! { #[serde(default)] struct Doc { limits: i32 } } },
        schema_with! {
            document! { #[serde(default)] struct Doc { #[serde(rename = "limit")] limits: i32 } }
        },
        schema_with! { document! { struct Doc { limit: i32 } } },
    ]);
}

#[test]
fn what_an_alias_or_a_constant_stands_for_is_seen() {
    assert_all_differ(&[
        schema_with! {
            document! { struct Cents(i32); }
            type Doc = Cents;
        },
        schema_with! {
            document! { struct Euros(i32); }
            type Doc = Euros;
        },
        schema_with! {
            const N: usize = 2;
            document! { struct Doc { sizes: [u8; N] } }
        },
        schema_with! {
            const N: usize = 3;
            document! { struct Doc { sizes: [u8; N] } }
        },
    ]);
}

#[test]
fn a_change_of_an_enum_in_a_document_is_seen() {
    macro_rules! kind {
        ($(#[$attr:meta])* $($variant:ident),*) => {
            schema_with! {
                #[derive(Clone, Copy, Debug, Default, PartialEq, DjogiEnum, Serialize, Deserialize)]
                #[djogi_enum(name = "layout_kind")]
                $(#[$attr])*
                pub enum Kind { #[default] $($variant),* }
                document! { struct Doc { kind: Kind } }
            }
        };
    }
    assert_all_differ(&[
        kind!(Car, Van),
        kind!(Car, Bus),
        kind!(Car, Van, Bus),
        kind!(
            #[serde(rename_all = "snake_case")]
            Car,
            Van
        ),
    ]);
}

#[test]
fn the_wrapper_of_a_document_is_seen() {
    macro_rules! row {
        ($($ty:tt)+) => {{
            #[model(table = "layout_documents", serialize)]
            #[derive(Clone, Debug, Deserialize)]
            pub struct Row {
                #[field(cache_json)]
                pub doc: $($ty)+,
            }
            <Row as WireForm>::SCHEMA.unwrap()
        }};
    }
    document! { struct Doc { limit: i32 } }
    let nullable = row!(Option<Jsonb<Doc>>);
    assert_all_differ(&[
        row!(Jsonb<Doc>),
        nullable,
        row!(serde_json::Value),
        row!(Option<serde_json::Value>),
    ]);
    // Change tracking stores nothing.
    assert_eq!(row!(Tracked<Option<Jsonb<Doc>>>), nullable);
}

mod cents {
    use super::*;

    pub fn serialize<S: serde::Serializer>(value: &i32, out: S) -> Result<S::Ok, S::Error> {
        (value * 100).serialize(out)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(from: D) -> Result<i32, D::Error> {
        i32::deserialize(from).map(|value| value / 100)
    }
}

/// Djogi cannot look into a conversion; its version stands for it.
#[test]
fn a_version_stands_for_a_conversion() {
    assert_all_differ(&[
        schema_with! {
            document! {
                struct Doc { #[serde(with = "cents")] #[cache_schema(version = "1")] price: i32 }
            }
        },
        schema_with! {
            document! {
                struct Doc { #[serde(with = "cents")] #[cache_schema(version = "2")] price: i32 }
            }
        },
    ]);
}

document! { struct Tree { size: i32, children: Vec<Tree> } }

#[model(table = "layout_trees", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Garden {
    #[field(cache_json)]
    pub tree: Jsonb<Tree>,
}

impl PartialEq for Tree {
    fn eq(&self, other: &Self) -> bool {
        self.size == other.size && self.children == other.children
    }
}

/// The parts of a schema that a type of the document can leave unsaid.
#[test]
fn type_arguments_in_a_document_are_seen() {
    #[derive(CacheSchema)]
    struct Limit<const N: u128>;
    struct Foreign<T>(T);
    #[derive(CacheSchema)]
    struct Versioned<T>(#[cache_schema(version = "1")] Foreign<T>);
    let _ = Versioned(Foreign(0)).0.0;
    assert_all_differ(&[
        Limit::<1>::SCHEMA,
        Limit::<{ 1 + (1 << 64) }>::SCHEMA,
        Versioned::<u8>::SCHEMA,
        Versioned::<i8>::SCHEMA,
    ]);
}

#[test]
fn the_standard_library_is_covered() {
    use std::{cell, collections, ffi, num, ops, path, sync};
    fn schemas<A: CacheSchema, B: CacheSchema>() -> [u64; 2] {
        [A::SCHEMA, B::SCHEMA]
    }
    assert_all_differ(
        &[
            schemas::<collections::BinaryHeap<u8>, collections::LinkedList<u8>>(),
            schemas::<ffi::CString, ffi::OsString>(),
            schemas::<path::PathBuf, String>(),
            schemas::<Result<u8, i8>, Result<i8, u8>>(),
            schemas::<num::NonZeroI128, num::Wrapping<u8>>(),
            schemas::<ops::RangeInclusive<u8>, ops::Bound<u8>>(),
        ]
        .concat(),
    );
    for schema in [
        schemas::<cell::Cell<u8>, sync::Mutex<u8>>(),
        schemas::<sync::atomic::AtomicU8, Box<u8>>(),
    ]
    .concat()
    {
        assert_eq!(schema, u8::SCHEMA);
    }
}

#[test]
fn a_document_may_contain_itself() {
    let row = Garden {
        tree: serde_json::from_str(r#"{"size":2,"children":[{"size":1,"children":[]}]}"#).unwrap(),
        ..Default::default()
    };
    let read = wire::from_slice::<Garden>(&wire::to_vec(&row).unwrap()).unwrap();
    assert_eq!(read, row);
}
