//! Generates `impl FromPgRow for T` — canonical row-decode.
//! # What
//! Emits one `impl` block per `#[model]`-annotated struct:
//! - `const COLUMNS: &'static [&'static str]` — column names in the
//!   canonical SELECT order (`id`, `created_at`, `updated_at`, then
//!   user fields in declaration order).
//! - `const COLUMN_LIST: &'static str` — the same names joined with
//!   `", "`, ready to interpolate into `SELECT {COLUMN_LIST} FROM t`
//!   and `RETURNING {COLUMN_LIST}` SQL text.
//! - `fn from_pg_row(row: &tokio_postgres::Row) -> Result<Self,
//! DjogiError>` — positional (ordinal) decode via `row.try_get(0)`,
//!   `row.try_get(1)`, … matching the `COLUMNS` order.
//! # Why ordinal, not name-based
//! Ordinal decode is O(N) per row (one `try_get(i)` per column);
//! name-based decode is O(N^2) (each `try_get(name)` does a linear
//! scan through `row.columns()`). For the typical `#[model]`
//! deriver — three framework fields plus a handful of user fields
//! the quadratic term is small but real, and CRUD call paths are
//! hot. The CRUD and QuerySet terminals now bake
//! `{Self::COLUMN_LIST}` into `SELECT` / `RETURNING` clauses, so the
//! wire order is always struct-field order and ordinal decode is
//! sound.
//! # Debug-build drift guard
//! Every `try_get(i)` is preceded by
//! `debug_assert_eq!(row.columns()[i].name(), Self::COLUMNS[i])`. If
//! a caller hand-rolls a SELECT that doesn't match `COLUMN_LIST`, or
//! if a future refactor reshapes the builder, the assert fires in
//! `cargo test` (which runs in debug mode by default). Release builds
//! drop the assert to keep decode a single `try_get(i)` with no
//! per-row overhead.
//! Column names come from the model's canonical storage records
//! ([`super::storage`]): raw-identifier fields (`r#type`) map to the
//! unprefixed column (`type`), matching the descriptor's convention.
//! # Where
//! Called from `mod.rs` after `inject::expand` has mutated the
//! struct, so the records include `id`, `created_at`, and
//! `updated_at` automatically at the front.

use proc_macro2::TokenStream;
use quote::quote;
use syn::ItemStruct;

use super::storage::StorageFields;

/// Emit `impl FromPgRow for <Struct>` — the canonical row-decode
/// contract used by every CRUD terminal and QuerySet terminal.
/// `storage` holds one validated record per struct field (framework
/// columns first), supplying each field's column name, wrapper shape,
/// bind strategy and at-rest codec.
pub fn expand(struct_item: &ItemStruct, storage: &StorageFields) -> TokenStream {
    let name = &struct_item.ident;
    let (impl_generics, ty_generics, where_clause) = struct_item.generics.split_for_impl();

    let col_names: Vec<&str> = storage.all().iter().map(|f| f.column.as_str()).collect();

    let n_cols = col_names.len();
    // COLUMN_LIST is the comma-joined form, baked at macro time. A
    // single `", ".join(...)` walk here avoids per-call allocation at
    // runtime.
    let column_list: String = col_names.join(", ");

    // Per-column decode: an encrypted field reads its stored bytes and
    // decodes them through its codec; widened types (i8/u8 → i16,
    // u16 → i32, u32 → i64, u64 → Decimal) read the wide wire type and
    // narrow it; direct types decode into the declared type. Each decode
    // rebuilds the field's exact `Option` / `Tracked` wrapper order.
    let field_assignments: Vec<TokenStream> = storage
        .all()
        .iter()
        .enumerate()
        .map(|(i, field)| {
            let fname = &field.ident;
            let decode_expr = field.decode_ordinal(i);
            quote! {
                #fname: #decode_expr
            }
        })
        .collect();

    // `COLUMNS` needs a typed slice literal for the const. Build it
    // from the collected names.
    let columns_lit = col_names.iter().map(|n| quote! { #n });

    quote! {
        impl #impl_generics ::djogi::__private::pg::FromPgRow
        for #name #ty_generics #where_clause
        {
            const COLUMNS: &'static [&'static str] = &[
                #(#columns_lit,)*
            ];

            const COLUMN_LIST: &'static str = #column_list;

            fn from_pg_row(
                row: &::djogi::__private::tokio_postgres::Row,
            ) -> ::std::result::Result<Self, ::djogi::DjogiError> {
                // Row must have at least `N_COLS` columns in canonical
                // order at positions 0..N_COLS. Callers that add extra
                // trailing columns (e.g. `annotate()` appending aggregate
                // aliases, or `select_related` appending aliased joined
                // columns) are allowed — the trailing columns are simply
                // ignored by this decoder and fielded by their own decode
                // paths (`AggregateTuple`, `FromJoinedPgRow`).
                // Release builds skip the asserts entirely; the
                // `try_get(i)` at each ordinal position still errors
                // with a typed decode error if the wire type doesn't
                // match, so misuse does not corrupt data — it just
                // loses the up-front panic diagnostics.
                ::std::debug_assert!(
                    ::djogi::__private::tokio_postgres::Row::columns(row).len() >= #n_cols,
                    "FromPgRow column-count mismatch: expected at least {}, got {}",
                    #n_cols,
                    ::djogi::__private::tokio_postgres::Row::columns(row).len(),
                );
                ::std::result::Result::Ok(Self {
                    #(#field_assignments,)*
                })
            }
        }
    }
}
