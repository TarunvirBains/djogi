//! Generates `impl ::djogi::pg::decode::FromJoinedPgRow for T`.
//! # What
//! Emits the prefix-aware row decoder for every `#[model]`-annotated struct.
//! The generated `from_joined_pg_row(row, prefix)` reads each field by name via
//! `row.try_get(...)`, letting the
//! `select_related` emitter decode both the parent (empty prefix) and a
//! child (e.g. `"rel_owner_id."`) from the same joined row without
//! column-name collisions.
//! # Why a sibling impl to `FromPgRow`
//! [`FromPgRow`](::djogi::pg::decode::FromPgRow) decodes by canonical
//! projection order and therefore has no prefix parameter. Joined decode
//! needs a caller-supplied alias stem, so the macro emits a sibling impl
//! with one `row.try_get` per field using stable alias mapping:
//! `"{prefix}{column_name}"` for generic joined rows and `o{idx}` / `n{idx}`
//! for legacy `__djogi_old__` / `__djogi_new__` decoding.
//! An empty prefix (`""`) degenerates to the same column names the model
//! declares directly. The macro intentionally does not derive joined decode
//! through `FromPgRow`: one path is positional, the other is name-based and
//! prefix-aware.
//! # How
//! Column name == field name, same convention the `from_row::expand`
//! uses. Injected framework fields (`id` / `created_at` / `updated_at`) are
//! included automatically because the macro iterates the post-injection
//! struct shape.
//! # Where
//! Called from `mod.rs` after `inject::expand` has mutated the struct, so the
//! iterator includes the framework fields without extra bookkeeping.

use proc_macro2::TokenStream;
use quote::quote;
use syn::ItemStruct;

use super::storage::StorageFields;

/// Generate the `FromJoinedPgRow` impl for `struct_item`.
/// `storage` holds one validated record per struct field (framework
/// columns first), supplying each field's column name, wrapper shape,
/// bind strategy and at-rest codec. The alias derived from `prefix` only
/// locates a column; an encrypted field always decodes under its own
/// codec binding.
pub fn expand(struct_item: &ItemStruct, storage: &StorageFields) -> TokenStream {
    let name = &struct_item.ident;
    let (impl_generics, ty_generics, where_clause) = struct_item.generics.split_for_impl();

    // One prefix-aware decode per field. Direct types read the declared
    // type by name; widened types (i8/u8/u16/u32/u64) read the wide wire
    // type and narrow it; encrypted fields read their stored bytes by name
    // and decode them through the codec. Each decode rebuilds the field's
    // exact `Option` / `Tracked` wrapper order.
    let field_assignments: Vec<TokenStream> = storage
        .all()
        .iter()
        .enumerate()
        .map(|(idx, field)| {
            let fname = &field.ident;
            let col_name = field.column.as_str();
            let col_name_expr = quote! {
                &::djogi::__private::pg::joined_alias_for_prefix(
                    prefix,
                    #idx,
                    #col_name,
                ) as &str
            };
            let decode_expr = field.decode_joined(col_name_expr);
            quote! {
                #fname: #decode_expr
            }
        })
        .collect();

    let debug_alias_guards: Vec<TokenStream> = storage
        .all()
        .iter()
        .enumerate()
        .map(|(idx, field)| {
            let col_name = field.column.as_str();
            quote! {
                {
                    let __expected_alias = ::djogi::__private::pg::joined_alias_for_prefix(
                        prefix,
                        #idx,
                        #col_name,
                    );
                    ::core::assert!(
                        __djogi_joined_columns.iter().any(|__column| __column.name() == __expected_alias),
                        "FromJoinedPgRow alias drift: prefix {:?} missing alias {:?} for field {:?} at position {}",
                        prefix,
                        __expected_alias,
                        #col_name,
                        #idx,
                    );
                }
            }
        })
        .collect();

    quote! {
        impl #impl_generics ::djogi::pg::decode::FromJoinedPgRow for #name #ty_generics #where_clause {
            fn from_joined_pg_row(
                row: &::djogi::__private::tokio_postgres::Row,
                prefix: &str,
            ) -> ::std::result::Result<Self, ::djogi::DjogiError> {
                #[cfg(debug_assertions)]
                {
                    let __djogi_joined_columns = row.columns();
                    #(#debug_alias_guards)*
                }
                ::std::result::Result::Ok(Self {
                    #(#field_assignments,)*
                })
            }
        }
    }
}
