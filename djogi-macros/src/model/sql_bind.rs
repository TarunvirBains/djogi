//! Bind and decode emitters shared by every generated write and read path.
//! # What
//! Every `#[model]` field reaches Postgres through one of three bind
//! strategies, chosen once per field when its storage record is built
//! (see [`super::storage`]):
//! - **Codec** — a `#[field(protected(codec = "..."))]` field binds the
//!   codec's encoded at-rest value and decodes stored bytes back through the
//!   same codec.
//! - **Widened** — `tokio-postgres` (via `postgres-types`) has no `ToSql` /
//!   `FromSql` for `u8`, `u16`, `u64`, and maps `i8` / `u32` to the wrong
//!   Postgres types for djogi's column definitions (`i8 → "char"`,
//!   `u32 → OID`). These five types bind through a wider carrier:
//!
//! | Rust type | SQL carrier | Wire type (bind) | Wire type (decode) |
//! |-----------|-------------|------------------|--------------------|
//! | `i8`      | `SMALLINT`  | `i16`            | `i16 → i8`         |
//! | `u8`      | `SMALLINT`  | `i16`            | `i16 → u8`         |
//! | `u16`     | `INTEGER`   | `i32`            | `i32 → u16`        |
//! | `u32`     | `BIGINT`    | `i64`            | `i64 → u32`        |
//! | `u64`     | `NUMERIC`   | `Decimal`        | `Decimal → u64`    |
//!
//! - **Direct** — every other type implements `ToSql` / `FromSql` for its
//!   column type and binds as declared.
//!
//! Each strategy honours the field's [`WrapperShape`] — the ordered
//! `Option` / `Tracked` layering of its declared type — so a value is
//! borrowed through exactly the wrappers it was declared with, SQL `NULL`
//! round-trips as `None`, and decoding rebuilds the declared wrapper order.
//!
//! All emitted paths are fully qualified (`::core::…`, `::djogi::…`) so the
//! generated code compiles regardless of what the adopter's module has in
//! scope under prelude names such as `Vec`, `Option` or `Sync`.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::Type;

use super::attrs::{FieldAttrs, unwrap_option, unwrap_schema_type, unwrap_tracked};

/// How a field's logical value binds to tokio-postgres.
/// Determined by [`BindKind::for_value`] from the value type left after the
/// field's `Option` / `Tracked` wrappers are removed. The variants carry the
/// widening conversion needed before a bind, or signal that no conversion is
/// required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindKind {
    /// The Rust type implements `ToSql` for the correct Postgres type directly.
    /// All standard types (`i16`, `i32`, `i64`, `f32`, `f64`, `bool`,
    /// `String`, `DateTime`, `Decimal`, `Uuid`, `HeerId`, etc.) land here.
    Direct,
    /// `i8` or `u8` → widen to `i16` before binding.
    WidenToI16,
    /// `u16` → widen to `i32` before binding.
    WidenToI32,
    /// `u32` → widen to `i64` before binding.
    WidenToI64,
    /// `u64` → widen to `rust_decimal::Decimal` before binding.
    WidenToDecimal,
}

impl BindKind {
    /// Bind kind for a field's logical value type — the type left after its
    /// `Option` / `Tracked` wrappers are removed (see [`WrapperShape::classify`]).
    pub fn for_value(value_ty: &Type) -> Self {
        let s = quote::quote!(#value_ty).to_string().replace(' ', "");
        let s = s.strip_prefix("::").unwrap_or(&s);
        match s {
            "i8" | "u8" => BindKind::WidenToI16,
            "u16" => BindKind::WidenToI32,
            "u32" => BindKind::WidenToI64,
            "u64" => BindKind::WidenToDecimal,
            _ => BindKind::Direct,
        }
    }

    /// Wire carrier type a widened value converts into; `None` for
    /// [`BindKind::Direct`].
    fn wide_type(&self) -> Option<TokenStream> {
        match self {
            BindKind::Direct => None,
            BindKind::WidenToI16 => Some(quote! { ::core::primitive::i16 }),
            BindKind::WidenToI32 => Some(quote! { ::core::primitive::i32 }),
            BindKind::WidenToI64 => Some(quote! { ::core::primitive::i64 }),
            BindKind::WidenToDecimal => Some(quote! { ::djogi::__private::rust_decimal::Decimal }),
        }
    }
}

/// Ordered `Option` / `Tracked` layering of a field's declared type.
///
/// The order matters: `Option<Tracked<T>>` and `Tracked<Option<T>>` both
/// store a nullable `T`, but they are different Rust types with different
/// dirty-tracking semantics, so every emitter that borrows, binds, decodes,
/// or dirty-checks a field reads this one classification instead of
/// recomputing independent "nullable" and "tracked" flags.
///
/// Any deeper or repeated nesting (`Option<Option<T>>`,
/// `Tracked<Tracked<T>>`, `Option<Tracked<Option<T>>>`, …) has no single
/// storage meaning and is rejected by [`WrapperShape::classify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapperShape {
    /// `T`
    Bare,
    /// `Option<T>` — SQL `NULL` is `None`.
    Nullable,
    /// `Tracked<T>` — written by `save` only when dirty.
    Tracked,
    /// `Option<Tracked<T>>` — written by `save` on every call, because the
    /// `None` ↔ `Some` transitions are invisible to the inner `Tracked`.
    NullableTracked,
    /// `Tracked<Option<T>>` — written by `save` only when dirty; the outer
    /// `Tracked` observes every assignment, including `None` ↔ `Some`.
    TrackedNullable,
}

impl WrapperShape {
    /// Classify `declared` and return the shape together with the logical
    /// value type under the wrappers.
    ///
    /// # Errors
    ///
    /// Returns an error spanned on `declared` for any nesting outside the
    /// five supported shapes.
    pub fn classify(declared: &Type) -> syn::Result<(Self, Type)> {
        let (after_option, outer_option) = unwrap_option(declared);
        let (shape, value) = if outer_option {
            match unwrap_tracked(&after_option) {
                Some(inner) => (WrapperShape::NullableTracked, inner),
                None => (WrapperShape::Nullable, after_option),
            }
        } else {
            match unwrap_tracked(declared) {
                Some(after_tracked) => match unwrap_option(&after_tracked) {
                    (inner, true) => (WrapperShape::TrackedNullable, inner),
                    (inner, false) => (WrapperShape::Tracked, inner),
                },
                None => (WrapperShape::Bare, declared.clone()),
            }
        };
        if unwrap_option(&value).1 || unwrap_tracked(&value).is_some() {
            return Err(syn::Error::new_spanned(
                declared,
                "unsupported `Option` / `Tracked` nesting for a `#[model]` field; \
                 supported field shapes are `T`, `Option<T>`, `Tracked<T>`, \
                 `Option<Tracked<T>>` and `Tracked<Option<T>>`",
            ));
        }
        Ok((shape, value))
    }

    /// `true` when the column is nullable (any `Option` layer).
    pub fn is_nullable(self) -> bool {
        matches!(
            self,
            WrapperShape::Nullable | WrapperShape::NullableTracked | WrapperShape::TrackedNullable
        )
    }

    /// `true` when the outermost wrapper is `Tracked`, so `is_dirty()` and
    /// `mark_clean()` apply to the field itself.
    pub fn is_outer_tracked(self) -> bool {
        matches!(self, WrapperShape::Tracked | WrapperShape::TrackedNullable)
    }

    /// Borrow the logical value held by the place expression `place`
    /// (e.g. `value.token`), looking through the declared wrappers.
    ///
    /// Evaluates to `&V` for a non-nullable shape and `Option<&V>` for a
    /// nullable one. The place is only borrowed, never moved, so callers can
    /// keep using the struct afterwards.
    pub fn borrow_value(self, place: &TokenStream) -> TokenStream {
        match self {
            WrapperShape::Bare => quote! { (&#place) },
            WrapperShape::Nullable => quote! { ::core::option::Option::as_ref(&#place) },
            WrapperShape::Tracked => quote! { ::core::ops::Deref::deref(&#place) },
            WrapperShape::NullableTracked => quote! {
                ::core::option::Option::map(
                    ::core::option::Option::as_ref(&#place),
                    |__djogi_tracked| ::core::ops::Deref::deref(__djogi_tracked),
                )
            },
            WrapperShape::TrackedNullable => quote! {
                ::core::option::Option::as_ref(::core::ops::Deref::deref(&#place))
            },
        }
    }

    /// Rebuild the declared wrapper order around a decoded logical value
    /// (`V` for a non-nullable shape, `Option<V>` for a nullable one).
    pub fn wrap_decoded(self, value: TokenStream) -> TokenStream {
        match self {
            WrapperShape::Bare | WrapperShape::Nullable => value,
            WrapperShape::Tracked | WrapperShape::TrackedNullable => {
                quote! { ::djogi::Tracked::new(#value) }
            }
            WrapperShape::NullableTracked => {
                quote! { ::core::option::Option::map(#value, ::djogi::Tracked::new) }
            }
        }
    }
}

/// Map a codec ID string to the fully-qualified type path of the
/// corresponding [`FieldCodec`](::djogi::field_codec::FieldCodec) impl.
///
/// This is the macro-side mirror of `::djogi::field_codec::REGISTRY`.
/// The returned path routes through `::djogi::__private::field_codec_aes`
/// so it resolves from the adopter crate (the `aes` submodule is
/// `pub(crate)` and invisible to external crates). Always prefixed with
/// `::djogi` so it resolves without a `use` statement.
pub fn codec_id_to_type_path(codec_id: &str) -> TokenStream {
    match codec_id {
        "aes256_gcm_v1" => quote! { ::djogi::__private::field_codec_aes::Aes256GcmV1 },
        _ => unreachable!(
            "codec_id_to_type_path called with unknown codec \"{codec_id}\"; \
             the macro should have validated this against KNOWN_CODEC_IDS at parse time"
        ),
    }
}

/// At-rest codec binding for one `#[field(protected(codec = "..."))]` field.
///
/// Carries what the bind and decode emitters need to route a value through
/// the field's `::djogi::field_codec::FieldCodec`: which codec to call, and
/// the column half of the identity an AEAD codec binds into its subkey and
/// additional authenticated data (AAD).
///
/// The model half of the identity is never the declaring struct's name: the
/// emitted calls pass `<Self as ::djogi::__private::StorageModel>::
/// STORAGE_OWNER` — the model that owns the table's storage, which for a
/// proxy is the root of its proxy chain. A proxy and its parent therefore
/// encode and decode the same column under one identity.
///
/// Every write path (create, bulk create / upsert, save) and every read path
/// (`FromPgRow`, `FromJoinedPgRow`) obtains its binding from the field's
/// storage record, which resolves it once through
/// [`FieldCodecBinding::for_field`]. Deriving the identity in exactly one
/// place keeps encode and decode in lockstep: ciphertext written by any write
/// path authenticates under the identity every read path supplies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldCodecBinding {
    /// Registered codec identifier, validated against `KNOWN_CODEC_IDS` when
    /// the `protected(...)` attribute is parsed.
    pub codec_id: String,
    /// SQL column name of the field (raw-identifier prefix stripped) — the
    /// column half of the identity.
    pub field: String,
}

impl FieldCodecBinding {
    /// Resolve the codec binding for one user field.
    ///
    /// Returns `None` when the field declares no at-rest codec (no
    /// `protected(...)` block, or a `protected(...)` block without `codec`).
    pub fn for_field(fa: &FieldAttrs, field: &syn::Ident) -> Option<Self> {
        let codec_id = fa.protected.as_ref()?.codec.clone()?;
        Some(Self {
            codec_id,
            field: crate::syn_util::column_name_from_ident(field),
        })
    }

    /// The storage owner's type name, as an expression valid inside any impl
    /// block of the model (`Self` is the model type).
    fn owner_expr(&self) -> TokenStream {
        Self::owner_of(&quote! { Self })
    }

    /// The storage owner's type name of `model`, which names the `#[model]`
    /// type (or `Self` inside one of its impl blocks).
    fn owner_of(model: &TokenStream) -> TokenStream {
        quote! { <#model as ::djogi::__private::StorageModel>::STORAGE_OWNER }
    }

    fn field_lit(&self) -> syn::LitStr {
        syn::LitStr::new(&self.field, proc_macro2::Span::call_site())
    }

    /// Emit an expression that encodes the value held at `place` into its
    /// at-rest form.
    ///
    /// `place` is a place expression of the field's declared type, which has
    /// the given `shape`. The logical value is only ever borrowed through
    /// [`WrapperShape::borrow_value`] — never moved — so the emitted
    /// expression is safe on a struct the caller keeps using afterwards (the
    /// `create_with_id` conflict fallback returns `value`, and
    /// `create_or_find` re-reads `row` after the insert).
    ///
    /// The expression evaluates to the codec's encoded type (`Option` of it
    /// when the shape is nullable; `None` stays `None`, so a nullable column
    /// stores SQL `NULL` without invoking the codec). An encode failure
    /// returns early from the enclosing function through `?` as
    /// `DjogiError::FieldCodecEncode`, so the enclosing function must return
    /// `Result<_, ::djogi::DjogiError>`.
    pub fn encode_expr(&self, shape: WrapperShape, place: &TokenStream) -> TokenStream {
        let codec_ty = codec_id_to_type_path(&self.codec_id);
        let model_lit = self.owner_expr();
        let field_lit = self.field_lit();
        let borrowed = shape.borrow_value(place);
        let map_err = quote! {
            |__e| {
                ::djogi::DjogiError::field_codec_encode(
                    #model_lit,
                    #field_lit,
                    <#codec_ty as ::djogi::field_codec::FieldCodec>::ID,
                    ::std::string::ToString::to_string(&__e),
                )
            }
        };
        if shape.is_nullable() {
            // `.transpose()` turns `Option<Result<Encoded, E>>` into
            // `Result<Option<Encoded>, E>` so a single `?` hoists the error
            // (a `?` inside the closure cannot work — the closure must return
            // the success value).
            quote! {
                ::core::option::Option::map(#borrowed, |__v| {
                    <#codec_ty as ::djogi::field_codec::FieldCodec>::encode(
                        #model_lit,
                        #field_lit,
                        __v,
                    )
                })
                .transpose()
                .map_err(#map_err)?
            }
        } else {
            quote! {
                <#codec_ty as ::djogi::field_codec::FieldCodec>::encode(
                    #model_lit,
                    #field_lit,
                    #borrowed,
                )
                .map_err(#map_err)?
            }
        }
    }

    /// Emit an expression that decodes the stored bytes produced by `stored`
    /// (an expression of type `Vec<u8>`, or `Option<Vec<u8>>` when
    /// `nullable`) into the logical value (`V` / `Option<V>`), authenticating
    /// under the storage owner of the model `owner` names.
    fn decode_expr(&self, nullable: bool, stored: TokenStream, owner: &TokenStream) -> TokenStream {
        let codec_ty = codec_id_to_type_path(&self.codec_id);
        let model_lit = Self::owner_of(owner);
        let field_lit = self.field_lit();
        let map_err = quote! {
            |__e| {
                ::djogi::DjogiError::field_codec_decode(
                    #model_lit,
                    #field_lit,
                    <#codec_ty as ::djogi::field_codec::FieldCodec>::ID,
                    ::std::string::ToString::to_string(&__e),
                )
            }
        };
        if nullable {
            quote! {
                ::core::option::Option::map(#stored, |__bytes| {
                    <#codec_ty as ::djogi::field_codec::FieldCodec>::decode(
                        #model_lit,
                        #field_lit,
                        &__bytes,
                    )
                })
                .transpose()
                .map_err(#map_err)?
            }
        } else {
            quote! {
                <#codec_ty as ::djogi::field_codec::FieldCodec>::decode(
                    #model_lit,
                    #field_lit,
                    &#stored,
                )
                .map_err(#map_err)?
            }
        }
    }
}

/// Erased parameter type for the create-path `&[&(dyn ToSql + Sync)]` slice.
fn erased_param_type() -> TokenStream {
    quote! { &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync) }
}

/// An owned `'static` expression holding the value to bind for `place`.
///
/// `owned` says whether `place` may be moved out of (a by-value row in the
/// bulk paths) or must only be borrowed (`self.field` in `save`, the create
/// paths that keep using `value`). Codec and widened values are produced from
/// a borrow either way: the codec encodes from `&V` and every widened type is
/// `Copy`.
fn bound_value(
    kind: &BindKind,
    shape: WrapperShape,
    place: &TokenStream,
    owned: bool,
    codec: Option<&FieldCodecBinding>,
) -> TokenStream {
    if let Some(codec) = codec {
        // The codec output binds directly (BYTEA for every shipped codec), so
        // the widening logic below never applies to an encoded field.
        return codec.encode_expr(shape, place);
    }
    if let Some(wide) = kind.wide_type() {
        let borrowed = shape.borrow_value(place);
        return if shape.is_nullable() {
            quote! {
                ::core::option::Option::map(#borrowed, |__v| {
                    <#wide as ::core::convert::From<_>>::from(*__v)
                })
            }
        } else {
            quote! { <#wide as ::core::convert::From<_>>::from(*#borrowed) }
        };
    }
    if owned {
        // `Tracked<T>: ToSql` and `Option<T>: ToSql`, so any shape binds as
        // declared once the value is owned.
        return place.clone();
    }
    let borrowed = shape.borrow_value(place);
    if shape.is_nullable() {
        // Method syntax: `Option::cloned` exists on both `Option<&T>` and
        // `Option<&mut T>`, so the path form is ambiguous; inherent method
        // lookup on the concrete `Option<&V>` resolves it.
        quote! { (#borrowed).cloned() }
    } else {
        quote! { ::core::clone::Clone::clone(#borrowed) }
    }
}

/// Emit a `__acc.push_bind(...)` statement for a `SqlAccumulator` bind site.
///
/// `place` names the field (`row.count` in the bulk paths, `self.count` in
/// the save path); `owned` is `true` when the place may be moved out of. When
/// `codec` is `Some`, the bound value is the field's encoded at-rest
/// representation from [`FieldCodecBinding::encode_expr`] — never the
/// plaintext.
pub fn push_bind_tokens(
    kind: &BindKind,
    shape: WrapperShape,
    place: TokenStream,
    owned: bool,
    codec: Option<&FieldCodecBinding>,
) -> TokenStream {
    let value = bound_value(kind, shape, &place, owned, codec);
    quote! { __acc.push_bind(#value) }
}

/// Emit a temporary declaration + slice-entry token pair for the
/// `create` / `create_with_id` / `create_or_find` `&[&(dyn ToSql + Sync)]`
/// params slice.
///
/// Those paths build a borrowed params slice before the INSERT. Converted
/// values (widened integers, codec-encoded bytes) must outlive the slice, so
/// they are declared as named `let` bindings **before** the slice literal.
/// Returns `(pre_decl, entry)` where:
/// - `pre_decl` — a `let __bind_<slot> = ...;` statement holding the widened
///   or encoded value, or the empty token stream for direct types.
/// - `entry` — `&__bind_<slot> as &(dyn ToSql + Sync)` when a temporary was
///   declared, or `&place as &(dyn ToSql + Sync)` for direct types.
///
/// `slot` is the zero-based index of the field in the user-field list, used
/// to generate a unique local binding name. `place` is only borrowed, so the
/// struct stays whole for callers that use it after the INSERT.
///
/// `codec` is required rather than defaulted so that every create-shaped
/// caller states, per field, whether the value crosses an at-rest codec.
/// When it is `Some`, the enclosing function must return
/// `Result<_, ::djogi::DjogiError>` so the encode error can propagate.
pub fn create_param_tokens(
    kind: &BindKind,
    shape: WrapperShape,
    place: TokenStream,
    slot: usize,
    codec: Option<&FieldCodecBinding>,
) -> (TokenStream, TokenStream) {
    let erased = erased_param_type();
    if codec.is_none() && matches!(kind, BindKind::Direct) {
        // `Tracked<T>`, `Option<T>` and their nestings implement `ToSql`, so
        // a direct field binds by borrowing the declared value in place.
        return (TokenStream::new(), quote! { &#place as #erased });
    }
    let bind_name = format_ident!("__bind_{}", slot);
    let value = bound_value(kind, shape, &place, false, codec);
    (
        quote! { let #bind_name = #value; },
        quote! { &#bind_name as #erased },
    )
}

/// Where a decode reads its column from.
enum ColumnRef<'a> {
    /// Ordinal position in the canonical `COLUMN_LIST` projection, plus the
    /// column name for diagnostics.
    Ordinal { idx: usize, name: &'a str },
    /// A name expression evaluating to `&str` (joined / aliased rows).
    Named(TokenStream),
}

fn decode_tokens(
    kind: &BindKind,
    shape: WrapperShape,
    column: ColumnRef<'_>,
    codec: Option<&FieldCodecBinding>,
    owner: &TokenStream,
) -> TokenStream {
    let nullable = shape.is_nullable();
    if let Some(codec) = codec {
        // The codec's `Encoded` type is always `Vec<u8>` (BYTEA), so the
        // stored bytes are read as such regardless of the decoded Rust type.
        let stored_ty = if nullable {
            quote! { ::core::option::Option<::std::vec::Vec<::core::primitive::u8>> }
        } else {
            quote! { ::std::vec::Vec<::core::primitive::u8> }
        };
        let stored = match &column {
            ColumnRef::Ordinal { idx, name } => quote! {
                ::djogi::__private::tokio_postgres::Row::try_get::<_, #stored_ty>(row, #idx)
                    .map_err(|__e| ::djogi::__private::pg::decode_failure(#name, &__e))?
            },
            ColumnRef::Named(name_expr) => quote! {
                ::djogi::__private::tokio_postgres::Row::try_get::<_, #stored_ty>(row, #name_expr)
                    .map_err(|__e| ::djogi::__private::pg::decode_failure(#name_expr, &__e))?
            },
        };
        return shape.wrap_decoded(codec.decode_expr(nullable, stored, owner));
    }

    let Some(wide) = kind.wide_type() else {
        // Direct types decode straight into the declared field type:
        // `Tracked<T>: FromSql` and `Option<T>: FromSql`, so the wrappers
        // are rebuilt by type inference.
        return match &column {
            ColumnRef::Ordinal { idx, name } => quote! {
                ::djogi::__private::pg::decode_at::<_>(row, #idx, #name)?
            },
            ColumnRef::Named(name_expr) => quote! {
                ::djogi::__private::tokio_postgres::Row::try_get::<_, _>(row, #name_expr)
                    .map_err(|__e| ::djogi::__private::pg::decode_failure(#name_expr, &__e))?
            },
        };
    };

    // Widened types: the helper reads the wide wire type and narrows it,
    // returning `V` / `Option<V>`; the declared wrappers are rebuilt after.
    let decoded = match (kind, &column, nullable) {
        (BindKind::WidenToDecimal, ColumnRef::Ordinal { idx, name }, false) => quote! {
            ::djogi::__private::pg::decode_u64_from_decimal(row, #idx, #name)?
        },
        (BindKind::WidenToDecimal, ColumnRef::Ordinal { idx, name }, true) => quote! {
            ::djogi::__private::pg::decode_opt_u64_from_decimal(row, #idx, #name)?
        },
        (BindKind::WidenToDecimal, ColumnRef::Named(name_expr), false) => quote! {
            ::djogi::__private::pg::decode_u64_from_decimal_by_name(row, #name_expr)?
        },
        (BindKind::WidenToDecimal, ColumnRef::Named(name_expr), true) => quote! {
            ::djogi::__private::pg::decode_opt_u64_from_decimal_by_name(row, #name_expr)?
        },
        (_, ColumnRef::Ordinal { idx, name }, false) => quote! {
            ::djogi::__private::pg::decode_narrowed::<#wide, _>(row, #idx, #name)?
        },
        (_, ColumnRef::Ordinal { idx, name }, true) => quote! {
            ::djogi::__private::pg::decode_narrowed_opt::<#wide, _>(row, #idx, #name)?
        },
        (_, ColumnRef::Named(name_expr), false) => quote! {
            ::djogi::__private::pg::decode_narrowed_by_name::<#wide, _>(row, #name_expr)?
        },
        (_, ColumnRef::Named(name_expr), true) => quote! {
            ::djogi::__private::pg::decode_narrowed_opt_by_name::<#wide, _>(row, #name_expr)?
        },
    };
    shape.wrap_decoded(decoded)
}

/// Emit the decode expression for one field in `FromPgRow::from_pg_row`,
/// reading ordinal position `col_idx` of the canonical projection.
///
/// `col_name` is the field's SQL column name (used in diagnostics). When
/// `codec` is `Some`, the stored bytes are read and decoded through the
/// codec with the binding's AAD pair; otherwise widened and direct types
/// decode through the `::djogi::__private::pg` helpers. The result always has
/// the field's declared type: the decoder rebuilds the exact wrapper order of
/// `shape`.
pub fn decode_field_tokens(
    kind: &BindKind,
    shape: WrapperShape,
    col_idx: usize,
    col_name: &str,
    codec: Option<&FieldCodecBinding>,
) -> TokenStream {
    decode_field_tokens_owned_by(kind, shape, col_idx, col_name, codec, &quote! { Self })
}

/// [`decode_field_tokens`] for a decoder outside the model's own impl
/// blocks — a visage's row decoder — where an encrypted field still
/// authenticates under the storage owner of `owner`, the `#[model]` type
/// that declares the field.
pub fn decode_field_tokens_owned_by(
    kind: &BindKind,
    shape: WrapperShape,
    col_idx: usize,
    col_name: &str,
    codec: Option<&FieldCodecBinding>,
    owner: &TokenStream,
) -> TokenStream {
    decode_tokens(
        kind,
        shape,
        ColumnRef::Ordinal {
            idx: col_idx,
            name: col_name,
        },
        codec,
        owner,
    )
}

/// Emit the decode expression for one field in
/// `FromJoinedPgRow::from_joined_pg_row`, reading the column named by
/// `col_name_expr` (an expression evaluating to `&str`, typically the
/// prefix-aware alias).
///
/// The alias only locates the column: an encrypted field still authenticates
/// under the field's own AAD pair, never under the alias.
pub fn decode_joined_field_tokens(
    kind: &BindKind,
    shape: WrapperShape,
    col_name_expr: TokenStream,
    codec: Option<&FieldCodecBinding>,
) -> TokenStream {
    decode_tokens(
        kind,
        shape,
        ColumnRef::Named(col_name_expr),
        codec,
        &quote! { Self },
    )
}

/// Emit the `rust_source_type` token for a specific Rust type string.
/// Unlike [`BindKind::for_value`], this function discriminates between
/// `i8` and `u8` (both widen to `i16` but carry different `RustSourceType`
/// variants for the CHECK projection).
/// `Decimal` / `rust_decimal::Decimal` returns `Some(RustSourceType::Decimal)`
/// even though the bind/decode path is `BindKind::Direct` (no shim)
/// the discriminator is read by the projection layer to emit a
/// structural CHECK enforcing rust_decimal's 96-bit-mantissa / scale-≤-28
/// representable range. .
pub fn rust_source_type_tokens_for_type(ty: &Type) -> TokenStream {
    let (inner, _nullable) = unwrap_schema_type(ty);
    let s = quote::quote!(#inner).to_string().replace(' ', "");
    let s = s.strip_prefix("::").unwrap_or(&s);
    match s {
        "i8" => quote! { ::std::option::Option::Some(::djogi::RustSourceType::I8) },
        "u8" => quote! { ::std::option::Option::Some(::djogi::RustSourceType::U8) },
        "u16" => quote! { ::std::option::Option::Some(::djogi::RustSourceType::U16) },
        "u32" => quote! { ::std::option::Option::Some(::djogi::RustSourceType::U32) },
        "u64" => quote! { ::std::option::Option::Some(::djogi::RustSourceType::U64) },
        // adopter `Decimal` columns project a structural CHECK
        // bounded by `rust_decimal::Decimal`'s 96-bit mantissa + scale ≤ 28.
        // No shim is emitted (rust_decimal has a native postgres-types impl);
        // the discriminator only steers the projection layer.
        "Decimal" | "rust_decimal::Decimal" => {
            quote! { ::std::option::Option::Some(::djogi::RustSourceType::Decimal) }
        }
        _ => quote! { ::std::option::Option::None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::quote;

    /// Token-stream text with every whitespace character removed, so
    /// assertions do not depend on `proc_macro2`'s spacing choices.
    fn compact(tokens: &TokenStream) -> String {
        tokens
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    fn user_field(tokens: TokenStream) -> syn::Field {
        let parsed: syn::ItemStruct =
            syn::parse2(quote! { struct Wrapper { #tokens } }).expect("wrapper struct parses");
        parsed
            .fields
            .into_iter()
            .next()
            .expect("wrapper declares one field")
    }

    fn secret_binding() -> FieldCodecBinding {
        FieldCodecBinding {
            codec_id: "aes256_gcm_v1".to_owned(),
            field: "token".to_owned(),
        }
    }

    fn shape_of(ty: TokenStream) -> syn::Result<(WrapperShape, String)> {
        let ty: Type = syn::parse2(ty).expect("type parses");
        WrapperShape::classify(&ty).map(|(shape, value)| (shape, compact(&quote!(#value))))
    }

    /// The model half of every codec call is the storage owner constant,
    /// never a literal struct name.
    const OWNER: &str = "<Selfas::djogi::__private::StorageModel>::STORAGE_OWNER";
    const ENCODE_CALL: &str = "<::djogi::__private::field_codec_aes::Aes256GcmV1as::djogi::field_codec::FieldCodec>::encode(<Selfas::djogi::__private::StorageModel>::STORAGE_OWNER,\"token\",";
    const ENCODE_ERROR: &str = "::djogi::DjogiError::field_codec_encode(<Selfas::djogi::__private::StorageModel>::STORAGE_OWNER,\"token\",<::djogi::__private::field_codec_aes::Aes256GcmV1as::djogi::field_codec::FieldCodec>::ID,";

    #[test]
    fn classify_recognises_the_five_supported_shapes() {
        assert_eq!(
            shape_of(quote!(String)).unwrap(),
            (WrapperShape::Bare, "String".into())
        );
        assert_eq!(
            shape_of(quote!(Option<String>)).unwrap(),
            (WrapperShape::Nullable, "String".into())
        );
        assert_eq!(
            shape_of(quote!(Tracked<String>)).unwrap(),
            (WrapperShape::Tracked, "String".into())
        );
        assert_eq!(
            shape_of(quote!(::std::option::Option<::djogi::Tracked<u8>>)).unwrap(),
            (WrapperShape::NullableTracked, "u8".into())
        );
        assert_eq!(
            shape_of(quote!(djogi::Tracked<Option<String>>)).unwrap(),
            (WrapperShape::TrackedNullable, "String".into())
        );
    }

    #[test]
    fn classify_rejects_every_deeper_or_repeated_nesting() {
        for ty in [
            quote!(Option<Option<String>>),
            quote!(Tracked<Tracked<String>>),
            quote!(Option<Tracked<Option<String>>>),
            quote!(Tracked<Option<Tracked<String>>>),
            quote!(Tracked<Option<Option<String>>>),
            quote!(Option<Tracked<Tracked<String>>>),
        ] {
            let rendered = ty.to_string();
            let err = shape_of(ty).expect_err(&rendered);
            assert!(
                err.to_string()
                    .contains("unsupported `Option` / `Tracked` nesting"),
                "{rendered}: {err}"
            );
        }
    }

    #[test]
    fn bind_kind_reads_the_value_type() {
        let (_, value) = WrapperShape::classify(&syn::parse_quote!(Tracked<Option<u64>>)).unwrap();
        assert_eq!(BindKind::for_value(&value), BindKind::WidenToDecimal);
        let (_, value) = WrapperShape::classify(&syn::parse_quote!(Option<::u8>)).unwrap();
        assert_eq!(BindKind::for_value(&value), BindKind::WidenToI16);
        let (_, value) = WrapperShape::classify(&syn::parse_quote!(String)).unwrap();
        assert_eq!(BindKind::for_value(&value), BindKind::Direct);
    }

    #[test]
    fn for_field_resolves_codec_and_aad_pair() {
        let field = user_field(quote! {
            #[field(protected(
                sensitivity = "secret",
                rationale = "encrypted",
                codec = "aes256_gcm_v1"
            ))]
            pub r#token: String
        });
        let fa = FieldAttrs::parse(&field).expect("field attrs parse");
        let ident = field.ident.as_ref().expect("named field");

        let binding = FieldCodecBinding::for_field(&fa, ident).expect("codec binding");
        // The identity's column half is the SQL column name: the
        // raw-identifier prefix is stripped, matching what every decode path
        // supplies.
        assert_eq!(binding, secret_binding());
    }

    #[test]
    fn for_field_is_none_without_a_codec() {
        for tokens in [
            quote! { pub plain: String },
            quote! {
                #[field(protected(sensitivity = "pii", rationale = "masked only"))]
                pub masked: String
            },
        ] {
            let field = user_field(tokens);
            let fa = FieldAttrs::parse(&field).expect("field attrs parse");
            let ident = field.ident.as_ref().expect("named field");
            assert_eq!(FieldCodecBinding::for_field(&fa, ident), None);
        }
    }

    #[test]
    fn create_param_tokens_encodes_codec_field_into_a_temporary() {
        let (pre, entry) = create_param_tokens(
            &BindKind::Direct,
            WrapperShape::Bare,
            quote! { value.token },
            3,
            Some(&secret_binding()),
        );
        let pre = compact(&pre);
        let entry = compact(&entry);

        assert!(pre.starts_with("let__bind_3="), "{pre}");
        assert!(
            pre.contains(&format!("{ENCODE_CALL}(&value.token)")),
            "{pre}"
        );
        assert!(pre.contains(ENCODE_ERROR), "{pre}");
        assert!(pre.ends_with(")?;"), "encode error must propagate: {pre}");
        // The slice binds the encoded temporary, never the plaintext field.
        assert_eq!(
            entry,
            "&__bind_3as&(dyn::djogi::__private::postgres_types::ToSql+::core::marker::Sync)"
        );
    }

    #[test]
    fn create_param_tokens_borrows_nullable_codec_field() {
        let (pre, entry) = create_param_tokens(
            &BindKind::Direct,
            WrapperShape::Nullable,
            quote! { value.token },
            0,
            Some(&secret_binding()),
        );
        let pre = compact(&pre);

        // `Option::as_ref` borrows in place so the struct stays whole for
        // callers that read it after the INSERT; `None` skips the codec.
        assert!(
            pre.contains("::core::option::Option::as_ref(&value.token)"),
            "{pre}"
        );
        assert!(pre.contains(&format!("{ENCODE_CALL}__v")), "{pre}");
        assert!(pre.contains(".transpose().map_err("), "{pre}");
        assert!(pre.contains(ENCODE_ERROR), "{pre}");
        assert!(
            !pre.contains("value.token.map("),
            "must not move the field: {pre}"
        );
        assert_eq!(
            compact(&entry),
            "&__bind_0as&(dyn::djogi::__private::postgres_types::ToSql+::core::marker::Sync)"
        );
    }

    #[test]
    fn encode_borrows_through_each_tracked_shape() {
        let binding = secret_binding();
        let tracked = compact(&binding.encode_expr(WrapperShape::Tracked, &quote! { row.token }));
        assert!(
            tracked.contains(&format!(
                "{ENCODE_CALL}::core::ops::Deref::deref(&row.token)"
            )),
            "{tracked}"
        );

        let nullable_tracked =
            compact(&binding.encode_expr(WrapperShape::NullableTracked, &quote! { row.token }));
        assert!(
            nullable_tracked.contains("::core::option::Option::as_ref(&row.token)"),
            "{nullable_tracked}"
        );
        assert!(
            nullable_tracked.contains("::core::ops::Deref::deref(__djogi_tracked)"),
            "{nullable_tracked}"
        );

        let tracked_nullable =
            compact(&binding.encode_expr(WrapperShape::TrackedNullable, &quote! { row.token }));
        assert!(
            tracked_nullable
                .contains("::core::option::Option::as_ref(::core::ops::Deref::deref(&row.token))"),
            "{tracked_nullable}"
        );
    }

    #[test]
    fn create_param_tokens_codec_overrides_widening() {
        // A codec binds its encoded output; the narrow-integer widening
        // shim must never wrap an encoded value.
        let (pre, _) = create_param_tokens(
            &BindKind::WidenToI16,
            WrapperShape::Bare,
            quote! { value.token },
            0,
            Some(&secret_binding()),
        );
        let pre = compact(&pre);
        assert!(pre.contains(ENCODE_CALL), "{pre}");
        assert!(!pre.contains("i16"), "{pre}");
    }

    #[test]
    fn create_param_tokens_without_codec_binds_the_field_directly() {
        let (pre, entry) = create_param_tokens(
            &BindKind::Direct,
            WrapperShape::TrackedNullable,
            quote! { value.title },
            0,
            None,
        );
        assert!(pre.is_empty());
        assert_eq!(
            compact(&entry),
            "&value.titleas&(dyn::djogi::__private::postgres_types::ToSql+::core::marker::Sync)"
        );
    }

    #[test]
    fn widened_binds_copy_through_every_shape() {
        let (pre, _) = create_param_tokens(
            &BindKind::WidenToI16,
            WrapperShape::TrackedNullable,
            quote! { value.level },
            1,
            None,
        );
        let pre = compact(&pre);
        assert!(
            pre.contains(
                "::core::option::Option::map(::core::option::Option::as_ref(::core::ops::Deref::deref(&value.level))"
            ),
            "{pre}"
        );
        assert!(
            pre.contains("<::core::primitive::i16as::core::convert::From<_>>::from(*__v)"),
            "{pre}"
        );

        let push = compact(&push_bind_tokens(
            &BindKind::WidenToDecimal,
            WrapperShape::Tracked,
            quote! { self.count },
            false,
            None,
        ));
        assert!(
            push.contains(
                "<::djogi::__private::rust_decimal::Decimalas::core::convert::From<_>>::from(*::core::ops::Deref::deref(&self.count))"
            ),
            "{push}"
        );
    }

    #[test]
    fn push_bind_tokens_binds_the_encoded_value() {
        let non_null = compact(&push_bind_tokens(
            &BindKind::Direct,
            WrapperShape::Bare,
            quote! { row.token },
            true,
            Some(&secret_binding()),
        ));
        assert!(non_null.starts_with("__acc.push_bind("), "{non_null}");
        assert!(
            non_null.contains(&format!("{ENCODE_CALL}(&row.token)")),
            "{non_null}"
        );
        assert!(non_null.contains(ENCODE_ERROR), "{non_null}");

        let nullable = compact(&push_bind_tokens(
            &BindKind::Direct,
            WrapperShape::NullableTracked,
            quote! { row.token },
            true,
            Some(&secret_binding()),
        ));
        assert!(
            nullable.contains("::core::option::Option::as_ref(&row.token)"),
            "{nullable}"
        );
        assert!(
            nullable.contains(&format!("{ENCODE_CALL}__v")),
            "{nullable}"
        );
        assert!(nullable.contains(ENCODE_ERROR), "{nullable}");
    }

    #[test]
    fn push_bind_tokens_clones_borrowed_direct_values_and_moves_owned_ones() {
        let owned = compact(&push_bind_tokens(
            &BindKind::Direct,
            WrapperShape::Tracked,
            quote! { row.title },
            true,
            None,
        ));
        assert_eq!(owned, "__acc.push_bind(row.title)");

        let borrowed = compact(&push_bind_tokens(
            &BindKind::Direct,
            WrapperShape::NullableTracked,
            quote! { self.title },
            false,
            None,
        ));
        assert!(
            borrowed.starts_with("__acc.push_bind((::core::option::Option::map("),
            "{borrowed}"
        );
        assert!(borrowed.ends_with(").cloned())"), "{borrowed}");
    }

    #[test]
    fn decode_rebuilds_the_declared_wrapper_order() {
        let binding = secret_binding();
        let tracked_nullable = compact(&decode_field_tokens(
            &BindKind::Direct,
            WrapperShape::TrackedNullable,
            4,
            "token",
            Some(&binding),
        ));
        assert!(
            tracked_nullable.starts_with("::djogi::Tracked::new(::core::option::Option::map("),
            "{tracked_nullable}"
        );
        // Decoding authenticates under the storage owner's identity, the
        // same pair every write path encodes with.
        assert!(
            tracked_nullable.contains(&format!("::decode({OWNER},\"token\",&__bytes")),
            "{tracked_nullable}"
        );
        assert!(
            tracked_nullable.contains(
                "try_get::<_,::core::option::Option<::std::vec::Vec<::core::primitive::u8>>>(row,4usize)"
            ),
            "{tracked_nullable}"
        );

        let nullable_tracked = compact(&decode_field_tokens(
            &BindKind::Direct,
            WrapperShape::NullableTracked,
            4,
            "token",
            Some(&binding),
        ));
        assert!(
            nullable_tracked
                .starts_with("::core::option::Option::map(::core::option::Option::map("),
            "{nullable_tracked}"
        );
        assert!(
            nullable_tracked.ends_with(",::djogi::Tracked::new)"),
            "{nullable_tracked}"
        );

        let widened = compact(&decode_joined_field_tokens(
            &BindKind::WidenToI32,
            WrapperShape::TrackedNullable,
            quote! { alias },
            None,
        ));
        assert_eq!(
            widened,
            "::djogi::Tracked::new(::djogi::__private::pg::decode_narrowed_opt_by_name::<::core::primitive::i32,_>(row,alias)?)"
        );
    }

    #[test]
    fn direct_decode_relies_on_the_declared_type() {
        let ordinal = compact(&decode_field_tokens(
            &BindKind::Direct,
            WrapperShape::TrackedNullable,
            2,
            "title",
            None,
        ));
        assert_eq!(
            ordinal,
            "::djogi::__private::pg::decode_at::<_>(row,2usize,\"title\")?"
        );
    }
}
