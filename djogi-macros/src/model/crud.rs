//! Generates `impl djogi::model::Model for T` — the five CRUD methods.
//! # What
//! For every `#[model]`-annotated struct this module emits:
//! ```ignore
//! impl ::djogi::model::Model for Post {
//! type Pk = ::djogi::types::HeerId;
//!
//! fn table_name() -> &'static str { "posts" }
//! fn pk_value(&self) -> &Self::Pk { &self.id }
//! fn descriptor() -> &'static ::djogi::ModelDescriptor { ... }
//!
//! fn get(ctx, id) -> impl Future<Output = Result<Self, DjogiError>> + Send { ... }
//! fn create(ctx, value) -> impl Future<Output = Result<Self, DjogiError>> + Send { ... }
//! fn save<'ctx>(&'ctx mut self, ctx: &'ctx mut DjogiContext)
//! -> impl Future<Output = Result<(), DjogiError>> + Send + 'ctx { ... }
//! fn delete(self, ctx) -> impl Future<Output = Result<(), DjogiError>> + Send { ... }
//! fn refresh_from_db<'ctx>(&'ctx self, ctx: &'ctx mut DjogiContext)
//! -> impl Future<Output = Result<Self, DjogiError>> + Send + 'ctx { ... }
//! }
//! ```
//! # Why `&mut DjogiContext`
//! V3's Q1 resolution settled on "each method takes `&mut DjogiContext`".
//! The context carries either a pool or an active transaction and pattern-matches
//! on the variant at each query dispatch boundary in the generated body (via
//! `::djogi::context::DjogiContext::inner_mut`). This unifies the call site
//! the same `Post::create(&mut ctx, post)` works whether `ctx` is pool-backed
//! or inside an `atomic()` transaction scope.
//! # Why the `'ctx` lifetime on `save` / `refresh_from_db`
//! `save` and `refresh_from_db` take `&self` and `&mut DjogiContext`. Both
//! borrows must outlive the returned future (RPITIT elision), so the method
//! introduces an explicit `'ctx` and ties both receivers plus the returned
//! future to it. `get`, `create`, and `delete` consume their `Self` / receive
//! by value, so they don't need the lifetime annotation — the returned future
//! only borrows from `ctx`, whose lifetime is inferred.
//! # Why `+ Send` on the Future
//! The returned `Future` carries `+ Send` explicitly because tokio's
//! multi-threaded runtime requires futures to be `Send` across `.await` points.
//! `&mut DjogiContext` is `Send` because the context only holds `Send` data.
//! # Path routing through `::djogi::__private`
//! Macro-generated code runs in the user's crate, which only has `djogi` as a
//! direct dependency. Direct paths like `::tokio_postgres::...` or
//! `::inventory::iter` would fail with E0433 unless the user explicitly added
//! those crates. To avoid that, all external crate references are routed through
//! `::djogi::__private::pg`, `::djogi::__private::inventory`, and
//! `::djogi::types`. This is the same convention established in Task 5
//! (`from_row.rs`) and Task 6 (`descriptor.rs`).
//! # `inventory::iter` — no parentheses
//! `::djogi::__private::inventory::iter::<T>` is a zero-sized type that
//! implements `IntoIterator`. It is NOT a function — calling it with `()` is a
//! type error. Use `.into_iter()` on the ZST directly, which Task 6 and the
//! Task 6 integration test already validate.
//! # SQL conventions
//! - Column name == Rust field name (snake_case). This matches the injection
//!   convention in `inject.rs` and the `FromRow` impl in `from_row.rs`.
//! - `create` omits `id`, `created_at`, and `updated_at` from the `INSERT`
//!   columns — the Postgres defaults (`heerid_next()`, `now()`) populate them.
//!   `RETURNING *` sends the full row back so the returned `Self` has all
//!   fields populated from the database.
//! - `save` sets all user fields plus `updated_at = now()`. Only user fields
//!   are written — `id` and `created_at` are immutable after creation.
//! - `delete` consumes `self` to prevent accidental use of a stale handle.
//! - `save` and `refresh_from_db` take `&self` and borrow `self` directly
//!   across the async block — Rust 2024 RPITIT captures `&self`'s lifetime
//!   into the returned future, so no clone-capture is needed. `Model: Send
//! + Sync` → `&Self: Send`, which keeps the returned future Send-bound.
//! # `pk = None` special case
//! Models with `#[model(pk = None)]` have no framework-injected `id` field
//! and declare their own primary key (possibly composite). does NOT
//! emit `impl Model for T` for these — the `Model` trait's `type Pk` requires
//! `postgres_types::ToSql`, which `()` does not implement, and choosing
//! any other dummy type would misrepresent the model's actual key shape.
//! Everything else (struct injection, `Default` impl, `FromRow`, descriptor
//! registration, Fields/Filter stubs) is still emitted for pk=none models,
//! so users can serialize, use struct-update syntax, and iterate descriptors.
//! They just can't call `::create`, `::get`, `.save()`, `.delete()`, or
//! `.refresh_from_db()`.
//! A future phase will introduce a separate trait or code path for
//! composite/user-managed PK models. deliberately excludes them
//! from `impl Model` rather than adding a shim that lies about the key.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::ItemStruct;

use super::attrs::{FieldAttrs, ModelAttrs, PkStrategy};
use super::portable_field_emit::{PortableFieldEmitInfo, PortableFieldKind};
use super::sql_bind::WrapperShape;
use super::storage::{StorageField, StorageFields};

/// The statement that enqueues an `on_commit` invalidation of the cached
/// row whose primary key `id` borrows, with `reason` and the `failure`
/// warning logged when the L2 backend rejects it.
///
/// Empty for a model that is not `cacheable`: Djogi does not cache a
/// generated model that stores a field encrypted at rest, so it has no
/// `Punnu` to invalidate (and `ctx.punnu::<Self>()` would not compile for it). Otherwise the
/// `if let` skips a context with no registered `Punnu`, and L2 failures
/// are logged at `warn!` by type only — L1 is still invalidated.
fn cache_invalidation(
    cacheable: bool,
    id: &TokenStream,
    reason: &TokenStream,
    failure: &str,
) -> TokenStream {
    if !cacheable {
        return TokenStream::new();
    }
    quote! {
        if let ::std::option::Option::Some(__punnu) = ctx.punnu::<Self>() {
            let __id_for_cache = ::core::clone::Clone::clone(#id);
            ctx.on_commit(move || async move {
                if let ::std::result::Result::Err(__e) = __punnu
                    .invalidate(&__id_for_cache, #reason)
                    .await
                {
                    ::djogi::__private::tracing::warn!(
                        target: "djogi::cache",
                        error_type = ::std::any::type_name_of_val(&__e),
                        model = ::std::any::type_name::<Self>(),
                        #failure,
                    );
                }
                ::std::result::Result::Ok(())
            });
        }
    }
}

/// The body of a write method, run inside the framework-owned event write
/// scope when the model emits events.
///
/// `body` is a sequence of statements that uses `ctx` and ends in an
/// expression of type `Result<T, DjogiError>`. For a `#[model(events)]`
/// model it runs inside `::djogi::__private::EventWriteScope` — a
/// transaction of its own on a pool-backed context, a savepoint inside an
/// enclosing transaction — with `ctx` rebound to the scope's context, so
/// the mutation, its outbox rows, its notifications and the statements its
/// hooks issue commit together or not at all; a `return` or `?` inside the
/// body ends the scoped block, which the scope then rolls back. Without
/// events the body runs inline, unchanged.
fn event_scoped(events: bool, body: TokenStream) -> TokenStream {
    if !events {
        return body;
    }
    quote! {
        let mut __djogi_event_scope =
            ::djogi::__private::EventWriteScope::open(ctx).await?;
        let __djogi_event_outcome = ::djogi::__private::EventWriteScope::catch(async {
            let ctx: &mut ::djogi::context::DjogiContext = __djogi_event_scope.context();
            #body
        })
        .await;
        __djogi_event_scope.finish(__djogi_event_outcome).await
    }
}

/// The refusal every write method of a proxy runs first.
///
/// Event policy belongs to the table's storage owner, and a proxy cannot
/// build the owner's event from its own columns, so a proxy of an owner
/// that publishes events refuses every write with
/// `DjogiError::ProxyEventWrite` — before any SQL, hook, tenant statement
/// or empty-input short-circuit. Whether the owner publishes is the
/// `StorageModel::STORAGE_EVENTS` constant the proxy inherits. Empty for a
/// model that owns its table.
fn proxy_write_guard(model_attrs: &ModelAttrs, operation: &str) -> TokenStream {
    if model_attrs.proxy_for.is_none() {
        return TokenStream::new();
    }
    quote! {
        ::djogi::__private::outbox::refuse_proxy_write::<Self>(#operation)?;
    }
}

fn old_new_returning_alias(prefix: &str, idx: usize, col: &str) -> String {
    match prefix {
        "__djogi_old__" => format!("o{idx}"),
        "__djogi_new__" => format!("n{idx}"),
        _ => format!("{prefix}{col}"),
    }
}

fn build_old_new_returning_suffix(all_cols: &[&str], include_new: bool) -> String {
    let mut s = if include_new {
        String::from(" RETURNING WITH (OLD AS __djogi_old, NEW AS __djogi_new)")
    } else {
        String::from(" RETURNING WITH (OLD AS __djogi_old)")
    };
    let mut first = true;
    for (idx, col) in all_cols.iter().enumerate() {
        if first {
            s.push(' ');
            first = false;
        } else {
            s.push_str(", ");
        }
        s.push_str("__djogi_old.");
        s.push_str(col);
        s.push_str(" AS \"");
        s.push_str(&old_new_returning_alias("__djogi_old__", idx, col));
        s.push('"');
    }
    if include_new {
        for (idx, col) in all_cols.iter().enumerate() {
            s.push_str(", __djogi_new.");
            s.push_str(col);
            s.push_str(" AS \"");
            s.push_str(&old_new_returning_alias("__djogi_new__", idx, col));
            s.push('"');
        }
    }
    s
}

/// Generate the full `impl Model for T` block.
/// Called from `mod.rs` after `inject::expand` has mutated `struct_item`, so
/// the field list already includes `id`, `created_at`, and `updated_at` at the
/// front.
/// `storage` holds the model's canonical per-field storage records (see
/// [`super::storage`]); every SQL column name, bind, and decode below is
/// derived from them so no write path can disagree with the row decoders.
/// `field_attrs` is aligned with `storage.user()` (the records' builder
/// checks the alignment).
/// `portable_field_info` is the shared per-field metadata vector built by
/// [`super::portable_field_emit::build`] in `mod.rs`. It is threaded
/// through here so the emitted `Model::__djogi_emit_field_predicate`
/// override agrees with `stubs::expand`'s `{Model}Fields` /
/// `{Model}SqlFields` accessor emission on column names, declared Rust
/// types, and the portable-kind classification. Re-deriving any of those
/// facts in `crud.rs` would let the override and the accessors drift
/// the metadata is the single source of truth.
pub fn expand(
    struct_item: &ItemStruct,
    model_attrs: &ModelAttrs,
    field_attrs: &[FieldAttrs],
    storage: &StorageFields,
    portable_field_info: &[PortableFieldEmitInfo],
) -> TokenStream {
    // pk = None skips Model impl in Task 8 adds a composite-PK-
    // aware version. The other macro outputs (struct, Default, FromRow,
    // descriptor, Fields/Filter stubs) are still emitted by other modules.
    if matches!(model_attrs.pk, PkStrategy::None) {
        return TokenStream::new();
    }

    // `#[model(table = "...", events)]` opts the model
    // into transactional outbox emission. We inline the outbox call at
    // macro-expansion time (not via a runtime `if has_outbox` branch)
    // so non-events models do not carry the `EventPayload` bound
    // implied by `emit_event`. Non-events emits nothing here — the
    // `if` gate on `events` compiles away entirely for those models.
    let emit_outbox_create = if model_attrs.events {
        quote! {
            ::djogi::outbox::emit_event(
                ctx,
                &row,
                ::djogi::outbox::OutboxAction::Create,
            ).await?;
        }
    } else {
        quote! {}
    };
    // `save` emits from the row its UPDATE returned; the caller's value is
    // rehydrated from that row only after the whole write succeeded.
    let emit_outbox_save = if model_attrs.events {
        quote! {
            ::djogi::outbox::emit_event(
                ctx,
                &row,
                ::djogi::outbox::OutboxAction::Save,
            ).await?;
        }
    } else {
        quote! {}
    };
    let emit_outbox_returning_save = quote! {
        <Self as ::djogi::model::Model>::__djogi_emit_save_outbox(
            ctx,
            &__pair.new,
        )
        .await
    };

    let emit_outbox_returning_save_override = if model_attrs.events {
        quote! {
            fn __djogi_emit_save_outbox<'ctx>(
                ctx: &'ctx mut ::djogi::context::DjogiContext,
                row: &'ctx Self,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<(), ::djogi::DjogiError>,
            > + ::std::marker::Send {
                async move {
                    ::djogi::outbox::emit_event(
                        ctx,
                        row,
                        ::djogi::outbox::OutboxAction::Save,
                    )
                    .await
                }
            }

            fn __djogi_emit_outbox_batch<'ctx>(
                ctx: &'ctx mut ::djogi::context::DjogiContext,
                rows: &'ctx [&'ctx Self],
                action: ::djogi::outbox::OutboxAction,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<(), ::djogi::DjogiError>,
            > + ::std::marker::Send {
                async move { ::djogi::outbox::emit_events_batch(ctx, rows, action).await }
            }

            // A count-only queryset update or delete of an events model
            // returns every changed row instead, so each publishes its
            // event; the returning terminals run in the event write scope.
            fn __djogi_update_emitting_events<'ctx>(
                stmt: ::djogi::query::UpdateStmt<Self>,
                ctx: &'ctx mut ::djogi::context::DjogiContext,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<u64, ::djogi::DjogiError>,
            > + ::std::marker::Send + 'ctx {
                async move {
                    let __pairs = stmt.execute_returning_pairs(ctx).await?;
                    ::std::result::Result::Ok(__pairs.len() as u64)
                }
            }

            fn __djogi_delete_emitting_events<'ctx>(
                qs: ::djogi::query::QuerySet<Self>,
                ctx: &'ctx mut ::djogi::context::DjogiContext,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<u64, ::djogi::DjogiError>,
            > + ::std::marker::Send + 'ctx {
                async move {
                    let __deleted = qs.delete_returning(ctx).await?;
                    ::std::result::Result::Ok(__deleted.len() as u64)
                }
            }
        }
    } else {
        quote! {}
    };

    // Djogi does not cache a model that maps a field encrypted at rest (its
    // decoded rows hold the plaintext), so it has no `Punnu` to invalidate:
    // every invalidation below — and the hook overrides generic bulk
    // writes call — is emitted only for cacheable models.
    let cacheable = !storage.has_encrypted();
    let on_save = quote! { ::djogi::cache::InvalidationReason::OnSave };
    let on_delete = quote! { ::djogi::cache::InvalidationReason::OnDelete };

    let emit_on_save_cache_invalidation_override = if cacheable {
        let invalidate_row = cache_invalidation(
            cacheable,
            &quote! { &row.id },
            &on_save,
            "Punnu::invalidate L2 backend failed during on_commit drain",
        );
        quote! {
            fn __djogi_enqueue_on_save_cache_invalidation<'ctx>(
                ctx: &'ctx mut ::djogi::context::DjogiContext,
                row: &'ctx Self,
            ) -> ::std::result::Result<(), ::djogi::DjogiError> {
                #invalidate_row
                ::std::result::Result::Ok(())
            }
        }
    } else {
        TokenStream::new()
    };

    let emit_bulk_on_save_cache_invalidation_override = if cacheable {
        quote! {
            fn __djogi_should_collect_bulk_update_ids(
                ctx: &::djogi::context::DjogiContext,
            ) -> bool {
                <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__djogi_is_transaction_backed_for_macros(
                    ctx,
                )
                    && ctx.punnu::<Self>().is_some()
            }

            fn __djogi_enqueue_bulk_on_save_cache_invalidation(
                ctx: &mut ::djogi::context::DjogiContext,
                ids: ::std::vec::Vec<Self::Pk>,
            ) -> ::std::result::Result<(), ::djogi::DjogiError> {
                if ids.is_empty() {
                    return ::std::result::Result::Ok(());
                }

                if let ::std::option::Option::Some(__punnu) = ctx.punnu::<Self>() {
                    ctx.on_commit(move || async move {
                        for __id_for_cache in ids {
                            if let ::std::result::Result::Err(__e) = __punnu
                                .invalidate(
                                    &__id_for_cache,
                                    #on_save,
                                )
                                .await
                            {
                                ::djogi::__private::tracing::warn!(
                                    target: "djogi::cache",
                                    error_type = ::std::any::type_name_of_val(&__e),
                                    model = ::std::any::type_name::<Self>(),
                                    "Punnu::invalidate L2 backend failed during on_commit drain",
                                );
                            }
                        }
                        ::std::result::Result::Ok(())
                    });
                }

                ::std::result::Result::Ok(())
            }
        }
    } else {
        TokenStream::new()
    };

    // Per-write invalidations: the saved row (`save`), the deleted row
    // (`delete`), a returning pair's new image and a `delete_returning`
    // snapshot. Empty token streams for a model Djogi does not cache.
    let invalidate_saved = cache_invalidation(
        cacheable,
        &quote! { &row.id },
        &on_save,
        "Punnu::invalidate L2 backend failed during on_commit drain",
    );
    let invalidate_deleted = cache_invalidation(
        cacheable,
        &quote! { &self.id },
        &on_delete,
        "Punnu::invalidate L2 backend failed during on_commit drain",
    );
    let invalidate_pair_new = cache_invalidation(
        cacheable,
        &quote! { &__pair.new.id },
        &on_save,
        "Punnu::invalidate L2 backend failed during on_commit drain (update_returning_pair)",
    );
    let invalidate_pair_new_versioned = cache_invalidation(
        cacheable,
        &quote! { &__pair.new.id },
        &on_save,
        "Punnu::invalidate L2 backend failed during on_commit drain (update_returning_pair versioned)",
    );
    let invalidate_deleted_snapshot = cache_invalidation(
        cacheable,
        &quote! { &__deleted.id },
        &on_delete,
        "Punnu::invalidate L2 backend failed during on_commit drain (delete_returning)",
    );

    let name = &struct_item.ident;
    let fields_name = format_ident!("{}Fields", name);
    let (impl_generics, ty_generics, where_clause) = struct_item.generics.split_for_impl();
    let table = &model_attrs.table;

    // -------------------------------------------------------------------------
    // Associated Pk type and pk_value() body — vary by PK strategy.
    // (pk = None is handled by the early return above.)
    // -------------------------------------------------------------------------
    let (pk_type_tokens, pk_value_body) = match &model_attrs.pk {
        PkStrategy::HeerId => (quote! { ::djogi::types::HeerId }, quote! { &self.id }),
        PkStrategy::RanjId => (quote! { ::djogi::types::RanjId }, quote! { &self.id }),
        PkStrategy::HeerIdDesc => (quote! { ::djogi::types::HeerIdDesc }, quote! { &self.id }),
        PkStrategy::RanjIdDesc => (quote! { ::djogi::types::RanjIdDesc }, quote! { &self.id }),
        PkStrategy::Serial => (quote! { i32 }, quote! { &self.id }),
        PkStrategy::None => unreachable!("handled by early return"),
        PkStrategy::Custom(path) => (quote! { #path }, quote! { &self.id }),
    };

    // -------------------------------------------------------------------------
    // User fields: all fields AFTER the framework-injected ones.
    // For HeerId/RanjId/Serial: id + created_at + updated_at = 3 to skip.
    // For None: created_at + updated_at = 2 to skip.
    // -------------------------------------------------------------------------
    // pk != "none" always injects 3 framework fields (id, created_at,
    // updated_at); `storage.user()` holds the user-declared fields that
    // follow them, aligned with `field_attrs`.
    let user_storage: &[StorageField] = storage.user();
    // Rust identifiers of the user fields (raw `r#` prefix kept) — member
    // access only, never SQL text.
    let user_fields: Vec<syn::Ident> = user_storage.iter().map(|f| f.ident.clone()).collect();

    let n_user = user_storage.len();

    // -------------------------------------------------------------------------
    // Canonical column list — the comma-joined sequence of column names in
    // struct-field order after injection. `id, created_at, updated_at,
    // <user_fields>`. Matches `FromPgRow::COLUMN_LIST` emitted by
    // `from_row.rs` byte-for-byte so the `SELECT {column_list}` and
    // `RETURNING {column_list}` SQL below is decoded positionally by
    // `FromPgRow::from_pg_row`.
    // Replaces the historical `SELECT *` / `RETURNING *` spelling — that
    // shape leaked DDL column order into the decode path and would
    // mis-decode against migrations that happen to list user columns
    // before framework columns (the `accounts` fixture is the
    // canonical example).
    // Column names are the storage records' canonical SQL names, so a
    // raw-identifier field (`r#type`) is the column `type` everywhere —
    // matching `stubs.rs` / `descriptor.rs` / `from_row.rs`.
    // -------------------------------------------------------------------------
    let framework_cols: [&str; 3] = ["id", "created_at", "updated_at"];
    let user_col_names: Vec<String> = user_storage.iter().map(|f| f.column.clone()).collect();
    let column_list: String = framework_cols
        .iter()
        .map(|s| (*s).to_string())
        .chain(user_col_names.iter().cloned())
        .collect::<Vec<_>>()
        .join(", ");

    // -------------------------------------------------------------------------
    // `create` SQL: INSERT with user fields only; DB handles the framework
    // columns via column defaults. `RETURNING {column_list}` brings back the
    // full row in canonical order for ordinal decode.
    // For zero-user-field models we must use `DEFAULT VALUES` — empty parens
    // `()` are invalid SQL and `INSERT ... () VALUES ()` is rejected by
    // Postgres. `DEFAULT VALUES` is standard SQL and Postgres-supported.
    // -------------------------------------------------------------------------
    // The user-column list shared by every INSERT below (create,
    // create_with_id, create_or_find, bulk create / upsert): canonical
    // column names in declaration order.
    let user_col_list: String = user_col_names.join(", ");
    let insert_sql = if n_user == 0 {
        format!("INSERT INTO {table} DEFAULT VALUES RETURNING {column_list}")
    } else {
        let insert_placeholders: Vec<String> = (1..=n_user).map(|i| format!("${i}")).collect();
        let insert_placeholder_list = insert_placeholders.join(", ");
        format!(
            "INSERT INTO {table} ({user_col_list}) VALUES ({insert_placeholder_list}) RETURNING {column_list}"
        )
    };

    // Create params: one &(dyn ToSql + Sync) per user field, in order.
    // Used to build the __params vec in the create body.
    // Widened types (i8/u8 → i16, u16 → i32, u32 → i64, u64 → Decimal) and
    // encrypted fields get a pre-declaration (`let __bind_N = widen_or_encode
    // (value.field)`) and a slice entry (`&__bind_N as …`). The declarations
    // must appear before the slice literal so the borrows are valid. For
    // direct types, the pre-declaration is empty and the entry is
    // `&value.field as …`. Every encrypted field is encoded here because the
    // storage record carries its codec — there is no separate lookup to miss.
    let (create_param_pre_decls, create_param_entries): (Vec<TokenStream>, Vec<TokenStream>) =
        user_storage
            .iter()
            .enumerate()
            .map(|(slot, f)| {
                let ident = &f.ident;
                f.slice_param(quote! { value.#ident }, slot)
            })
            .unzip();

    // -------------------------------------------------------------------------
    // `save` — dirty-aware SqlAccumulator-based SET emission (Task 2).
    // The save() body now builds the SET list at runtime using SqlAccumulator
    // so it can conditionally include or skip Tracked<T> fields depending on
    // their `is_dirty()` flag. Non-Tracked fields are unconditional (always
    // emitted).
    // Two shapes are emitted per user field at macro-expansion time:
    // 1. Tracked field — runtime-conditional:
    // if self.<field>.is_dirty() {
    // if __first { __first = false; } else { __acc.push_sql(", "); }
    // __acc.push_sql("<col> = ");
    // __acc.push_bind((*self.<field>).clone());
    // }
    // 2. Non-Tracked field — always emitted (behavioral regression guard):
    // if __first { __first = false; } else { __acc.push_sql(", "); }
    // __acc.push_sql("<col> = ");
    // __acc.push_bind(self.<field>.clone());
    // After the user-field loop:
    // if !__first { __acc.push_sql(", "); } // comma if any user col emitted
    // __acc.push_sql("updated_at = now()");   // always present
    // If ALL Tracked fields are clean AND there are no non-Tracked fields,
    // the SQL is `UPDATE t SET updated_at = now() WHERE id = $1 RETURNING …`
    // no leading comma, valid Postgres.
    // Using Postgres `now()` (not a client-side `OffsetDateTime::now_utc()`
    // bound) keeps the timestamp source consistent with the column's
    // `DEFAULT now()` on INSERT: all writes use the same server clock, so
    // `created_at <= updated_at` always holds across clients with drifted clocks.
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // Task 3 — version field detection for optimistic locking.
    // Find the single `#[field(version)]`-annotated user field (validated
    // to exist at most once, with type i32 or i64, by `mod.rs`'s
    // `validate_version_fields`). When present:
    // - SET: append `{col} = {col} + 1` (unconditional, after user cols).
    // The version field is EXCLUDED from the dirty-aware user-field loop
    // below — it always gets its special `col + 1` fragment regardless of
    // dirty state.
    // - WHERE: append `AND {col} = $n` binding the current in-memory value.
    // This is the optimistic-lock predicate: if another writer bumped the
    // version, the WHERE won't match and Postgres returns 0 rows.
    // - Zero rows → `DjogiError::LockConflict`.
    // When absent (no version field): current behavior (no change).
    // -------------------------------------------------------------------------
    let version_field_info: Option<(syn::Ident, String)> = user_storage
        .iter()
        .zip(field_attrs.iter())
        .find_map(|(f, fa)| fa.version.then(|| (f.ident.clone(), f.column.clone())));

    // Build per-field token fragments for the runtime accumulator loop.
    // Version field is excluded here — it gets its own special SET fragment.
    // The shape decides dirty gating:
    // - `Tracked<T>` / `Tracked<Option<T>>`: the outer `Tracked` observes
    //   every assignment (including `None` <-> `Some` for the nullable
    //   form), so the column is written only when it is dirty.
    // - `Option<Tracked<T>>`: written on every save. The inner `Tracked`
    //   cannot see the `None` -> `Some(clean)` and `Some(_)` -> `None`
    //   transitions, so gating on it would skip real changes. Prefer
    //   `Tracked<Option<T>>` for full dirty tracking of an optional field.
    // - Untracked fields: written on every save.
    // `self.<field>` is only borrowed: the bind clones (direct), copies
    // (widened) or encodes from a borrow (encrypted).
    let save_set_fragments: Vec<TokenStream> = user_storage
        .iter()
        .zip(field_attrs.iter())
        .filter_map(|(f, fa)| {
            // Version field has its own SET emission: `col = col + 1`.
            // Exclude it from the dirty-aware user-field loop.
            if fa.version {
                return None;
            }
            let ident = &f.ident;
            let col_eq = format!("{} = ", f.column);
            let push_stmt = f.push_bind(quote! { self.#ident }, false);
            let assignment = quote! {
                if __first { __first = false; } else { __acc.push_sql(", "); }
                __acc.push_sql(#col_eq);
                #push_stmt;
            };
            Some(if f.shape.is_outer_tracked() {
                quote! {
                    if self.#ident.is_dirty() {
                        #assignment
                    }
                }
            } else {
                quote! { { #assignment } }
            })
        })
        .collect();

    // After save() rehydrates self via RETURNING, walk every Tracked field
    // and call mark_clean(). `Tracked::new(T)` already constructs with dirty=false
    // so this is defensive — but required by the Task 2 contract so that future
    // in-place rehydration changes cannot silently break the invariant.
    // Shapes:
    // - `Tracked<T>` / `Tracked<Option<T>>`: `self.#f.mark_clean()`
    // - `Option<Tracked<T>>`: mark the inner `Tracked` clean when `Some`.
    let mark_clean_fragments: Vec<TokenStream> = user_storage
        .iter()
        .filter_map(|f| {
            let ident = &f.ident;
            match f.shape {
                WrapperShape::Tracked | WrapperShape::TrackedNullable => {
                    Some(quote! { self.#ident.mark_clean(); })
                }
                // `ref mut __t` borrows the inner Tracked<T> in place;
                // `mark_clean()` takes `&mut self`.
                WrapperShape::NullableTracked => Some(quote! {
                    if let ::std::option::Option::Some(ref mut __t) = self.#ident {
                        __t.mark_clean();
                    }
                }),
                WrapperShape::Bare | WrapperShape::Nullable => None,
            }
        })
        .collect();

    // Static prefix for the save accumulator. We begin the SET clause body here.
    // The save accumulator prefix. The WHERE + RETURNING suffix is appended
    // dynamically in the save body once we know how many bind slots the SET
    // list consumed (i.e., `__acc.bind_count() + 1` gives the id's `$n`).
    let save_acc_prefix = format!("UPDATE {table} SET ");

    // -------------------------------------------------------------------------
    // `get` SQL: SELECT * WHERE id = $1. `id` comes in as an owned Self::Pk.
    // -------------------------------------------------------------------------
    let get_sql = format!("SELECT {column_list} FROM {table} WHERE id = $1");

    let id_param_for_get = match &model_attrs.pk {
        PkStrategy::HeerId
        | PkStrategy::RanjId
        | PkStrategy::HeerIdDesc
        | PkStrategy::RanjIdDesc
        | PkStrategy::Serial
        | PkStrategy::Custom(_) => {
            quote! { &id as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync) }
        }
        PkStrategy::None => unreachable!("handled by early return"),
    };

    // -------------------------------------------------------------------------
    // `refresh_from_db` — same query as get, but binds `&self.id` directly.
    // Like save, RPITIT captures `&self` so no pre-capture clone is needed.
    // -------------------------------------------------------------------------
    let refresh_id_param = match &model_attrs.pk {
        PkStrategy::HeerId
        | PkStrategy::RanjId
        | PkStrategy::HeerIdDesc
        | PkStrategy::RanjIdDesc
        | PkStrategy::Serial
        | PkStrategy::Custom(_) => {
            quote! { &self.id as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync) }
        }
        PkStrategy::None => unreachable!("handled by early return"),
    };

    // -------------------------------------------------------------------------
    // `delete` SQL: DELETE WHERE id = $1. `self` is consumed (moved in).
    // -------------------------------------------------------------------------
    let delete_sql = format!("DELETE FROM {table} WHERE id = $1");
    // An events model's `delete` publishes the row the database removed —
    // never the caller's possibly stale copy — and nothing when no row
    // matched, so its DELETE returns the row.
    let delete_returning_row_sql =
        format!("DELETE FROM {table} WHERE id = $1 RETURNING {column_list}");

    let owned_pk_param = match &model_attrs.pk {
        PkStrategy::HeerId
        | PkStrategy::RanjId
        | PkStrategy::HeerIdDesc
        | PkStrategy::RanjIdDesc
        | PkStrategy::Serial
        | PkStrategy::Custom(_) => {
            quote! { &self.id as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync) }
        }
        PkStrategy::None => unreachable!("handled by early return"),
    };

    // -------------------------------------------------------------------------
    // `descriptor()` — this model's own descriptor, from the associated
    // constant `descriptor.rs` emits. No inventory search: a lookup keyed on
    // the bare type name returns whichever registration comes first when
    // two models share a name, which would hand one model another's
    // protection metadata. The function-local static gives the descriptor a
    // single address for the life of the process.
    // -------------------------------------------------------------------------
    // `__djogi_table_storage()` hands query validation the at-rest
    // classification of every column of the model's table — for a proxy,
    // its storage owner's full column set — so a query value naming an
    // encrypted column is refused before SQL is built.
    let type_name_lit = name.to_string();
    let descriptor_impl = quote! {
        fn descriptor() -> &'static ::djogi::ModelDescriptor {
            static __DJOGI_DESCRIPTOR: ::djogi::ModelDescriptor =
                <#name>::__DJOGI_MODEL_DESCRIPTOR;
            &__DJOGI_DESCRIPTOR
        }

        fn __djogi_table_storage() -> ::djogi::__private::TableStorage {
            ::djogi::__private::TableStorage::new(
                #type_name_lit,
                <Self as ::djogi::__private::StorageModel>::STORAGE_TABLE,
                <Self as ::djogi::__private::StorageModel>::TABLE_COLUMNS,
            )
            .owned_by(
                <Self as ::djogi::__private::StorageModel>::STORAGE_OWNER,
                <Self as ::djogi::__private::StorageModel>::STORAGE_EVENTS,
            )
        }
    };

    // -------------------------------------------------------------------------
    // Proxy default-filter / default-order overrides.
    // For proxy models (`#[model(proxy_for = Parent, default_filter = |f| ...,
    // default_order = [(field, Asc|Desc), ...])]`), emit overrides for
    // `Model::default_filter_condition` and `Model::default_order_by` so
    // every freshly constructed `QuerySet<Self>` starts with the proxy's
    // state already AND-composed / appended.
    // Non-proxy models emit nothing here — the trait's default impls
    // (`None` / empty `Vec`) inline to a no-op at every `QuerySet::new()`
    // call site. Zero-cost for the common case.
    // The default-filter override threads the lowered SQL fragment
    // through `Condition::__from_raw_sql_fragment` — the
    // `#[doc(hidden)]` constructor that wraps the `pub(crate)`
    // `Condition::RawSql` variant. The fragment is `&'static str`,
    // baked at expand time, so no allocation runs at queryset
    // construction.
    // The default-order override emits a `Vec::with_capacity(N)` followed
    // by `.push(OrderExpr::Column { ... })` per parsed `(field, Asc|Desc)`
    // tuple. NULL position defaults to `NullsOrder::Default` (matching
    // the queryset convention from `query/order.rs`).
    // Lower the proxy default-filter closure to SQL once; reuse the string in
    // both `default_filter_condition` and `__soft_delete_inclusive_condition`
    // (the latter is only emitted when the model is also soft-deletable).
    // Calling `lower_default_filter_to_sql` twice on the same closure would be
    // harmless but wasteful — share the lowered form here.
    let proxy_filter_sql: Option<String> = match &model_attrs.proxy_default_filter {
        Some(closure) => match crate::model::proxy::lower_default_filter_to_sql(closure) {
            Ok(s) => Some(s),
            Err(err) => return err.to_compile_error(),
        },
        None => None,
    };
    // Build the `default_filter_condition` override. Four cases:
    // 1. Not a proxy, not soft-deletable → trait default (`None`), no override.
    // 2. Not a proxy, IS soft-deletable → emit `deleted_at IS NULL` only.
    // 3. IS a proxy, not soft-deletable → emit proxy SQL fragment only (existing behaviour).
    // 4. IS a proxy AND soft-deletable → emit AND(proxy SQL, deleted_at IS NULL).
    //
    // The `deleted_at IS NULL` leaf is constructed via
    // `Condition::__is_null_leaf(<M as SoftDeletable>::COLUMN)` — routing
    // through the trait const keeps a future per-model column-rename override
    // working without changing this emission.
    let proxy_default_filter_override = match (&proxy_filter_sql, model_attrs.soft_deletable) {
        (None, false) => quote! {},
        (None, true) => {
            // Case 2: soft-deletable only.
            quote! {
                fn default_filter_condition() -> ::std::option::Option<
                    ::djogi::query::internal::Condition,
                > {
                    ::std::option::Option::Some(
                        ::djogi::query::internal::Condition::__is_null_leaf(
                            <Self as ::djogi::SoftDeletable>::COLUMN,
                        ),
                    )
                }
            }
        }
        (Some(sql), false) => {
            // Case 3: proxy only — unchanged from the original behaviour.
            quote! {
                fn default_filter_condition() -> ::std::option::Option<
                    ::djogi::query::internal::Condition,
                > {
                    ::std::option::Option::Some(
                        ::djogi::query::internal::Condition::__from_raw_sql_fragment(#sql),
                    )
                }
            }
        }
        (Some(sql), true) => {
            // Case 4: proxy AND soft-deletable. AND the two leaves together.
            quote! {
                fn default_filter_condition() -> ::std::option::Option<
                    ::djogi::query::internal::Condition,
                > {
                    ::std::option::Option::Some(
                        ::djogi::query::internal::Condition::and(
                            ::djogi::query::internal::Condition::__from_raw_sql_fragment(#sql),
                            ::djogi::query::internal::Condition::__is_null_leaf(
                                <Self as ::djogi::SoftDeletable>::COLUMN,
                            ),
                        ),
                    )
                }
            }
        }
    };
    // Override `Model::__soft_delete_inclusive_condition` for models that are
    // BOTH a proxy AND soft-deletable. The bypass must preserve the proxy scope
    // (dropping only the soft-delete leaf) — returning `None` here would expose
    // proxy-scoped-out rows through `objects_including_deleted()`. Non-proxy
    // soft-deletable models inherit the trait default (`None`), which is correct:
    // there is no proxy scope to preserve.
    let soft_delete_inclusive_condition_override =
        match (&proxy_filter_sql, model_attrs.soft_deletable) {
            (Some(sql), true) => {
                quote! {
                    #[doc(hidden)]
                    fn __soft_delete_inclusive_condition() -> ::std::option::Option<
                        ::djogi::query::internal::Condition,
                    > {
                        ::std::option::Option::Some(
                            ::djogi::query::internal::Condition::__from_raw_sql_fragment(#sql),
                        )
                    }
                }
            }
            _ => quote! {},
        };
    let proxy_default_order_override = if model_attrs.proxy_default_order.is_empty() {
        quote! {}
    } else {
        let n = model_attrs.proxy_default_order.len();
        let pushes: Vec<TokenStream> = model_attrs
            .proxy_default_order
            .iter()
            .map(|(field_ident, dir)| {
                // Canonical SQL column — a raw identifier (`r#type`) orders
                // by the column `type`.
                let column_lit = crate::syn_util::column_name_from_ident(field_ident);
                let dir_tokens = match dir {
                    crate::model::proxy::OrderDir::Asc => {
                        quote! { ::djogi::query::Direction::Asc }
                    }
                    crate::model::proxy::OrderDir::Desc => {
                        quote! { ::djogi::query::Direction::Desc }
                    }
                };
                quote! {
                    // Use the `#[doc(hidden)]` constructor — the variant
                    // is `#[non_exhaustive]`, so downstream-crate literal
                    // construction is rejected. The constructor lives in
                    // the djogi crate where the variant is defined.
                    __out.push(::djogi::query::OrderExpr::__from_macro_column(
                        #column_lit,
                        #dir_tokens,
                        ::djogi::query::NullsOrder::Default,
                    ));
                }
            })
            .collect();
        quote! {
            fn default_order_by() -> ::std::vec::Vec<::djogi::query::OrderExpr> {
                let mut __out = ::std::vec::Vec::with_capacity(#n);
                #(#pushes)*
                __out
            }
        }
    };

    // -------------------------------------------------------------------------
    // 6 — `__delta_should_tombstone` override for soft-deletable
    // models.
    // The delta-sync fetcher in `djogi::query::refresh` calls
    // `item.__delta_should_tombstone()` to decide whether to route a fetched
    // row to the tombstones set (evict from Punnu) or to the live-items list
    // (upsert into Punnu). The `Model` trait carries a default impl that
    // always returns `false`, so non-soft-deletable models pay zero overhead
    // (the vtable slot folds to a constant in practice).
    // For `#[model(soft_deletable)]` models we emit an override that forwards
    // to `<Self as ::djogi::SoftDeletable>::deleted_at(self).is_some()`. The
    // override lives in the same `impl Model for Self` block emitted here (in
    // `crud.rs`) because:
    // 1. This is the only place the full `impl Model for T` block is assembled
    // adding it in `soft_deletable.rs` would require a second `impl Model`
    // block on the same type, which Rust rejects.
    // 2. `model_attrs.soft_deletable` is already read by path-routing (see
    // `soft_deletable::expand`) so reading it here adds zero new state.
    // Path routing: `::djogi::SoftDeletable` follows the macro-path-routing
    // convention — public re-export path,
    // no `__private` indirection needed because the trait is not sealed via a
    // private token.
    // -------------------------------------------------------------------------
    let delta_should_tombstone_override = if model_attrs.soft_deletable {
        quote! {
            #[doc(hidden)]
            fn __delta_should_tombstone(&self) -> bool {
                <Self as ::djogi::SoftDeletable>::deleted_at(self).is_some()
            }
        }
    } else {
        quote! {}
    };

    // -------------------------------------------------------------------------
    // `Model::__djogi_emit_field_predicate` override.
    // Generates the `(field_name, LookupOp)` -> SQL emission dispatch
    // for every PK-backed model. The emitted body matches on
    // `(field.field_name(), field.op())`, dispatches to the hidden
    // `::djogi::__private::query::portable_emit::*` helpers for portable
    // field kinds, and falls through to typed `PortablePredicateError`
    // variants for anything else.
    // # Why match `(field_name, op)` rather than `field_name` alone
    // Each portable field has a small set of supported operators
    // (Eq/Neq/In/NotIn for every kind, plus ordering for scalars,
    // string-pattern arms for `String`, null-test arms for `Option<U>`).
    // Matching on the pair lets each arm bind the correct concrete
    // payload type — Sassi's `FieldPredicate::value` is type-erased as
    // `Arc<dyn Any + Send + Sync>` and the macro is the only place
    // that knows the user's declared Rust `V` type.
    // # Why per-field wildcard arms are mandatory
    // `LookupOp` is `#[non_exhaustive]` and the macro output expands
    // in adopter crates. An exhaustive match would force every
    // adopter to recompile when sassi adds a new `LookupOp` variant.
    // Each known portable field gets a `(field_name, op) =>
    // UnsupportedLookup { field, op }` catch-all so future operators
    // surface as typed errors rather than as downstream compilation
    // failures.
    // # Final unknown-field arm
    // After every known portable arm, a single `(name, _) =>
    // UnsupportedField { field: name }` arm catches anything else
    // SQL-only fields, relation/visage paths, computed-FTS columns,
    // `Jsonb`/`Vec`/spatial wrappers, and user types whose portable
    // parity has not been validated. The portable cache/refresh
    // boundary already rejects upstream queries that would touch
    // these fields; the typed runtime error here is belt-and-braces
    // for any future macro path that ends up wrapping one in a
    // `DjogiField`.
    // # Path routing
    // The override spells Sassi inspection types through
    // `::djogi::types::*`,
    // emit helpers through `::djogi::__private::query::portable_emit::*`,
    // and all error / context types through
    // `::djogi::__private::query::*` so the impl block compiles in
    // adopter crates that depend only on `djogi`.
    let emit_field_predicate_override = emit_djogi_emit_field_predicate(name, portable_field_info);

    // -------------------------------------------------------------------------
    // Tenant setup, emitted for every model and called before the first
    // statement of every generated method. The setting follows the auth
    // context, not the model: a table without a `tenant_key` can carry a
    // row policy that reads `app.tenant_id`, and its triggers can read a
    // table that does. `auto_set_tenant_for` in `djogi/src/query/terminal.rs`
    // holds the rules, and limits the missing-tenant warning to models with
    // a `tenant_key`.
    // -------------------------------------------------------------------------
    let auto_set_tenant = quote! {
        <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__auto_set_tenant_for_macros(
            ctx,
            <Self as ::djogi::model::Model>::descriptor(),
        )
        .await?;
    };

    // A hook holds the context and can leave another tenant applied to it, so
    // the setup is repeated after each hook, before the method goes on to the
    // database or returns to its caller.
    let resync_tenant = quote! {
        <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__resync_tenant_for_macros(
            ctx,
            <Self as ::djogi::model::Model>::descriptor(),
        )
        .await
    };

    // A model with hooks needs a rollback point immediately before the
    // tenant setup so a failing pre-hook can restore the original
    // tenant/auth scope. The caller gets the hook's own error: restoring
    // fails only when the hook left the transaction aborted or the
    // connection is gone, and every later statement fails then as well.
    let snapshot_auth_state_before_auto_set = if model_attrs.hooks {
        quote! {
            let __djogi_auth_snapshot =
                <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__snapshot_auth_state_for_macros(
                    ctx,
                );
        }
    } else {
        TokenStream::new()
    };

    // -------------------------------------------------------------------------
    // Per-method async bodies.
    // -------------------------------------------------------------------------
    // Every generated body reaches `DjogiContext`'s execution helpers
    // through the sealed `MacroSupportExt` trait, called with
    // fully-qualified syntax —
    // `<::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(ctx, ...)`
    // — decoding rows via `FromPgRow::from_pg_row`. The trait is sealed:
    // adopter code cannot implement it, and the methods left the inherent
    // `DjogiContext` surface, so a direct `ctx.__query_opt_for_macros(...)`
    // call from an adopter no longer resolves. Fully-qualified syntax names
    // the trait at the call-site, so no `use` import is emitted. This mirrors
    // the `::djogi::__bypass::RawAccessExt::raw_execute(ctx, ...)` form.
    // See `djogi/src/context/macro_support.rs`.
    let get_body = quote! {
        async move {
            #auto_set_tenant
            let __params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                #id_param_for_get,
            ];
            match <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                ctx, #get_sql, __params,
            )
            .await? {
                ::std::option::Option::Some(__row) => {
                    <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__row)
                }
                ::std::option::Option::None => {
                    ::std::result::Result::Err(::djogi::DjogiError::not_found(#table))
                }
            }
        }
    };

    // detect `#[field(sequence_within = "parent_col")]`.
    // `field_attrs[i]` maps 1:1 to `user_fields[i]` because both skip
    // the framework columns at the front. At most one field may
    // declare the attribute today (multi-scope sequencing is future
    // work); a `compile_error!` token fires when users violate that.
    // When set, the generated `create` body preempts the main INSERT
    // with a counter upsert against the companion table
    // `<table>_seq_<parent_col>` (hand-written by the caller today;
    // the DDL side-channel emission is DEFERRED per the Task
    // 6 outbox deferral pattern). The upsert returns the next seq
    // value which is then assigned to the sequence field on `value`
    // before the row INSERT emits. Rollback of the caller's
    // `atomic()` scope cleans both the counter increment and the
    // main row.
    // The parent field must be shaped `ForeignKey<T>` where
    // `T::Pk = HeerId` — the macro binds
    // `value.<parent>.key().as_i64()` to a `BIGINT parent_id`
    // column. RanjId and Serial parents are a future extension
    // (companion-table shape + bind path must change in lockstep).
    let seq_within_fields: Vec<(usize, &str)> = field_attrs
        .iter()
        .enumerate()
        .filter_map(|(i, fa)| fa.sequence_within.as_deref().map(|s| (i, s)))
        .collect();
    // `value` must be mutable when any of the following participates:
    // - `sequence_within` (assigns the counter back into the seq field)
    // - `#[model(hooks)]` (`before_create(&mut value, ctx)`)
    // - `#[model(auditable)]` (`value.__djogi_auditable_populate(ctx)`
    // mutates `created_by` in place when auth is present and the field
    // is currently None)
    // A single shared flag keeps the binding choice explicit.
    let value_must_be_mut =
        !seq_within_fields.is_empty() || model_attrs.hooks || model_attrs.auditable;
    let create_value_binding_default = if value_must_be_mut {
        quote! { let mut value = value; }
    } else {
        quote! { let value = value; }
    };
    let (sequence_compile_err, sequence_upsert_preamble, create_value_binding) =
        if seq_within_fields.len() > 1 {
            let msg = "models may declare #[field(sequence_within = ...)] on at most one field; \
                       multi-scope sequencing is a future extension";
            (
                quote! { ::std::compile_error!(#msg); },
                quote! {},
                create_value_binding_default.clone(),
            )
        } else if let Some(&(seq_idx, parent_col)) = seq_within_fields.first() {
            let seq_field_ident = &user_fields[seq_idx];
            // The parent is named by its SQL column; member access needs the
            // field's Rust identifier, which keeps any raw `r#` prefix.
            let Some(parent_field) = storage.user_column(parent_col) else {
                let msg = format!(
                    "`sequence_within = \"{parent_col}\"` does not name a field of this model"
                );
                return syn::Error::new_spanned(seq_field_ident, msg).to_compile_error();
            };
            let parent_col_ident = &parent_field.ident;
            let parent_col = parent_field.column.as_str();
            let seq_table = format!("{table}_seq_{parent_col}");
            let upsert_sql = format!(
                "INSERT INTO {seq_table} (parent_id, last_seq) VALUES ($1, 1) \
                 ON CONFLICT (parent_id) DO UPDATE SET last_seq = {seq_table}.last_seq + 1 \
                 RETURNING last_seq"
            );
            let preamble = quote! {
                // Counter upsert — same ctx as the main INSERT so a
                // rollback cleans the increment alongside the row.
                // `ForeignKey::key()` returns the parent's Pk
                // (HeerId for the supported case); `.as_i64()` binds
                // to the companion table's `parent_id BIGINT`
                // column. Uses the public-but-hidden ctx helper so
                // macro-emitted code can dispatch through either Pool
                // or Transaction variants without reaching into the
                // crate-private ContextInner.
                let __seq_parent_id: i64 = value.#parent_col_ident.key().as_i64();
                let __seq_params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] =
                    &[&__seq_parent_id];
                let __seq_row = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_one_for_macros(
                    ctx, #upsert_sql, __seq_params,
                )
                .await?;
                let __seq_val: i64 = ::djogi::__private::tokio_postgres::Row::try_get(
                    &__seq_row,
                    "last_seq",
                ).map_err(|e| ::djogi::__private::pg::decode_failure("last_seq", &e))?;
                value.#seq_field_ident = __seq_val;
            };
            // `value` is already mutable via `create_value_binding_default`
            // (sequence_within forces it on through `value_must_be_mut`).
            (quote! {}, preamble, create_value_binding_default.clone())
        } else {
            (quote! {}, quote! {}, create_value_binding_default.clone())
        };

    // Hook dispatch wrapping the INSERT.
    // When `#[model(hooks)]` is set, `before_create(&mut value, ctx)` runs
    // before the INSERT (may mutate the in-memory value or abort the whole
    // operation by returning Err) and `after_create(&row, ctx)` runs after
    // the outbox write (hook sequence:
    // before_create -> INSERT -> outbox -> after_create -> on_commit drain).
    // For non-hooks models both branches collapse to empty `TokenStream`
    // (no `quote!` invocation) so opt-out paths emit zero codegen.
    // The dispatch itself routes through
    // `::djogi::__private::hooks::ModelHooks` per the macro-path-routing
    // convention; the `HasHooks` impl satisfies the bound
    // at the use site without any runtime branch.
    let (before_create_call, after_create_call) = if model_attrs.hooks {
        let before_create_call = quote! {
            if let ::std::result::Result::Err(__djogi_hook_err) =
                <Self as ::djogi::__private::hooks::ModelHooks>::before_create(
                    &mut value,
                    ctx,
                )
                .await
            {
                let _ = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__restore_auth_state_for_macros(
                    ctx, __djogi_auth_snapshot,
                )
                .await;
                return ::std::result::Result::Err(__djogi_hook_err);
            }
            #resync_tenant?;
        };
        (
            before_create_call,
            quote! {
                let __djogi_hook_outcome =
                    <Self as ::djogi::__private::hooks::ModelHooks>::after_create(
                        &row,
                        ctx,
                    )
                    .await;
                let __djogi_resync_outcome = #resync_tenant;
                __djogi_hook_outcome?;
                __djogi_resync_outcome?;
            },
        )
    } else {
        (TokenStream::new(), TokenStream::new())
    };

    // Composition populator for `#[model(auditable)]`.
    // When the flag is set, the model emitter also produced an inherent
    // `__djogi_auditable_populate(&mut self, ctx: &mut DjogiContext)`
    // method (see `compose::auditable::expand`). Call it BEFORE the user
    // `before_create` hook so user code can inspect or override the
    // populated `created_by` value (spec line 990). The populator
    // contains an `if self.created_by.is_none()` guard so a user-set
    // value at construction time is never clobbered (spec line 1062).
    // Models without `auditable` emit empty TokenStream — zero
    // dispatch overhead at the create path and the inherent method is
    // never emitted.
    let auditable_populate = if model_attrs.auditable {
        quote! {
            value.__djogi_auditable_populate(ctx);
        }
    } else {
        TokenStream::new()
    };

    let create_body_statements = quote! {
            #snapshot_auth_state_before_auto_set
            #auto_set_tenant
            #create_value_binding
            // Composition populator runs BEFORE the user
            // `before_create` hook so user hooks can inspect/override
            // the populated `created_by` value. Per spec line 1032 the
            // canonical sequence is:
            // #auto_set_tenant
            // #create_value_binding
            // #auditable_populate ← here
            // #before_create_call
            // #sequence_upsert_preamble
            // ... INSERT, outbox, after_create ...
            // Empty TokenStream when `#[model(auditable)]` is absent
            // zero codegen for opt-out models.
            #auditable_populate
            // before_create fires before ANY DB write on
            // the create path (including the sequence_within counter upsert
            // below). Per the hook ordering contract "before -> DB -> outbox -> after":
            // a hook returning Err must leave the database untouched, so
            // the counter upsert MUST run after this point — otherwise
            // an aborted create would still increment the per-parent
            // counter, leaking sequence numbers on validation failure.
            // Returning Err short-circuits via `?` — no upsert, no
            // INSERT, no outbox row, surrounding atomic() rolls back
            // through standard error propagation.
            #before_create_call
            // Counter upsert (if `#[field(sequence_within = ...)]` is
            // declared) runs AFTER before_create so the hook may mutate
            // `value.<parent>` and have the upsert key off the updated
            // parent_id. Aborted hooks never reach this point.
            #sequence_upsert_preamble
            // Widened-type temporaries (empty for direct-mapped types).
            // Must be declared before the slice literal so the borrows live
            // long enough.
            #(#create_param_pre_decls)*
            let __params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                #(#create_param_entries,)*
            ];
            let __raw_row = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_one_for_macros(
                ctx, #insert_sql, __params,
            )
            .await?;
            let row = <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__raw_row)?;
            // outbox emission (no-op for non-events models). An events
            // model runs this whole body inside its event write scope, so
            // the outbox row commits or rolls back with `row`.
            #emit_outbox_create
            // after_create runs AFTER the outbox emission
            // per the hook sequence: "after_create … can read the just-inserted
            // row, can read the just-written outbox row." Order is load-
            // bearing.
            #after_create_call
            ::std::result::Result::Ok(row)
    };
    let create_scoped = event_scoped(model_attrs.events, create_body_statements);
    let create_guard = proxy_write_guard(model_attrs, "create");
    let create_body = quote! {
        async move {
            #create_guard
            #create_scoped
        }
    };

    // -------------------------------------------------------------------------
    // Task 3 — version-aware save body fragments.
    // Two shapes depending on whether a version field exists:
    // A. No version field (current behavior, preserved): after user-field
    // fragments, append `updated_at = now()` and WHERE `id = $n`.
    // Use `__query_one_for_macros` (errors on zero rows).
    // B. Version field present: append `updated_at = now(), {ver_col} = {ver_col} + 1`
    // and WHERE `id = $n AND {ver_col} = $m` binding the current in-memory
    // version. Use `__query_opt_for_macros` and map `None` →
    // `DjogiError::LockConflict`. `DjogiError::LockConflict` wraps a
    // `DbError::other(...)` message-only error — no Postgres SQLSTATE
    // comes from a zero-row UPDATE (Postgres returns 0 rows without an
    // error code when the WHERE clause matches nothing).
    // -------------------------------------------------------------------------

    // Hook dispatch wrapping the UPDATE.
    // When `#[model(hooks)]` is set, `before_save(self, ctx)` runs before
    // the UPDATE composes (may mutate `*self` or abort the whole operation
    // by returning Err) and `after_save(&*self, ctx)` runs after the
    // outbox emission AND after the `*self = row` rehydration so the hook
    // observes server-side defaults, triggers, and any DB-bumped column
    // values (hook sequence:
    // before_save -> UPDATE -> outbox -> after_save -> on_commit drain).
    // Critical placement notes:
    // - `save()` works directly on `&mut self`; unlike `create()` there is
    // no local `value` binding. Pass `self` (re-borrow `&mut self`) into
    // `before_save` and `&*self` (immutable re-borrow after rehydration)
    // into `after_save`.
    // - In Shape B (version-aware), `after_save` MUST be placed inside the
    // `Some(__raw_row)` success branch — the `None` arm returns
    // `LockConflict` early and `after_save` would observe stale state
    // that was never written to the DB.
    // For non-hooks models both branches collapse to empty `TokenStream`
    // (no `quote!` invocation) so opt-out paths emit zero codegen.
    //
    let (before_save_call, after_save_call) = if model_attrs.hooks {
        let before_save_call = quote! {
            if let ::std::result::Result::Err(__djogi_hook_err) =
                <Self as ::djogi::__private::hooks::ModelHooks>::before_save(
                    self,
                    ctx,
                )
                .await
            {
                let _ = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__restore_auth_state_for_macros(
                    ctx, __djogi_auth_snapshot,
                )
                .await;
                return ::std::result::Result::Err(__djogi_hook_err);
            }
            #resync_tenant?;
        };
        (
            before_save_call,
            // `row` is the UPDATE's returned row — the values `self` is
            // rehydrated to once the write has succeeded.
            quote! {
                let __djogi_hook_outcome =
                    <Self as ::djogi::__private::hooks::ModelHooks>::after_save(
                        &row,
                        ctx,
                    )
                    .await;
                let __djogi_resync_outcome = #resync_tenant;
                __djogi_hook_outcome?;
                __djogi_resync_outcome?;
            },
        )
    } else {
        (TokenStream::new(), TokenStream::new())
    };

    let save_body_statements = if let Some((ver_ident, ver_col)) = &version_field_info {
        // Shape B — version-aware save.
        let ver_set = format!(", {ver_col} = {ver_col} + 1");
        let ver_where = format!(" AND {ver_col} = ");
        let ver_conflict_msg =
            format!("optimistic lock conflict: {ver_col} mismatch in table {table}");
        quote! {
                #snapshot_auth_state_before_auto_set
                #auto_set_tenant
                // before_save fires after auto_set_tenant
                // is in scope (so the hook can read tenant context) but
                // before the UPDATE composes its SET clause. Returning Err
                // short-circuits — no UPDATE, no outbox row.
                #before_save_call
                // Build the SET clause dynamically. Tracked<T> fields are only
                // included when dirty; non-Tracked fields are always included.
                // The version field is excluded from the dirty loop — it always
                // gets `{ver_col} = {ver_col} + 1` appended after updated_at.
                let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#save_acc_prefix);
                {
                    let mut __first = true;
                    #(#save_set_fragments)*
                    // `updated_at = now()` always present. Comma if any user col fired.
                    if !__first { __acc.push_sql(", "); }
                    __acc.push_sql("updated_at = now()");
                    // Version counter — always incremented, not dirty-gated.
                    __acc.push_sql(#ver_set);
                }
                // WHERE id = $n AND {ver_col} = $m
                __acc.push_sql(" WHERE id = ");
                let __id_val = self.id.clone();
                __acc.push_bind(__id_val);
                // Bind current in-memory version for the optimistic-lock predicate.
                // If DB version != in-memory version, Postgres returns 0 rows.
                __acc.push_sql(#ver_where);
                let __ver_val = self.#ver_ident.clone();
                __acc.push_bind(__ver_val);
                __acc.push_sql(::std::concat!(" RETURNING ", #column_list));
                let (__sql, __binds) = __acc.into_parts();
                let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                    __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
                // Use query_opt: a zero-row UPDATE is not a driver error — Postgres
                // returns no rows silently when the WHERE predicate matches nothing.
                // We map None → LockConflict so the caller can branch on it.
                match <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                    ctx, &__sql, &__params,
                )
                .await? {
                    ::std::option::Option::Some(__raw_row) => {
                        let row: Self = <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__raw_row)?;
                        // The outbox payload and after_save read the returned
                        // row: server-side defaults, triggers and the bumped
                        // version counter (hook sequence: "after_save … reads
                        // DB truth, not pre-call value"). MUST stay inside the
                        // success arm — the None branch (LockConflict) skips
                        // both.
                        #emit_outbox_save
                        #after_save_call
                        // Enqueue on_commit cache invalidation. The
                        // callback is captured by value so it does not
                        // need to borrow ctx after the SQL completes. A
                        // model that stores a field encrypted at rest is
                        // not cached by Djogi and emits nothing here; otherwise
                        // the `if let Some(...)` gate skips a context with
                        // no registered Punnu. Pool-backed contexts log a
                        // warn and drop the callback — no special-case
                        // needed here. L2 backend errors are logged at
                        // `warn!` level: L1 is still correctly invalidated.
                        #invalidate_saved
                        ::std::result::Result::Ok(row)
                    }
                    ::std::option::Option::None => {
                        // Zero rows updated — DB version has moved ahead of our
                        // in-memory version. Signal optimistic lock conflict.
                        // after_save deliberately NOT dispatched here: the
                        // UPDATE didn't mutate the row.
                        ::std::result::Result::Err(
                            ::djogi::DjogiError::LockConflict(
                                ::djogi::DbError::other(#ver_conflict_msg)
                            )
                        )
                    }
                }
        }
    } else {
        // Shape A — no version field.
        quote! {
                #snapshot_auth_state_before_auto_set
                #auto_set_tenant
                // before_save fires after auto_set_tenant
                // is in scope (so the hook can read tenant context) but
                // before the UPDATE composes its SET clause. Returning Err
                // short-circuits — no UPDATE, no outbox row.
                #before_save_call
                // Build the SET clause dynamically. Tracked<T> fields are only
                // included when dirty; non-Tracked fields are always included.
                // `__first` tracks whether we have emitted any SET assignment yet
                // so comma insertion is correct regardless of which fields fire.
                let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#save_acc_prefix);
                {
                    let mut __first = true;
                    #(#save_set_fragments)*
                    // `updated_at = now()` is always appended. If any user column
                    // was emitted above, we need a leading comma; otherwise it is
                    // the first (and only) assignment.
                    if !__first { __acc.push_sql(", "); }
                    __acc.push_sql("updated_at = now()");
                }
                // Append WHERE id = $<next> RETURNING <column_list>.
                // Emit the WHERE prefix as raw SQL, then let push_bind append the
                // `$n` placeholder and store the id value. RETURNING is appended
                // as raw SQL AFTER the bind so it follows the positional slot.
                __acc.push_sql(" WHERE id = ");
                // Clone id so push_bind (requires 'static) can take ownership.
                // HeerId, RanjId, and i32 (Serial) are all Clone + ToSql + Send + Sync + 'static.
                let __id_val = self.id.clone();
                __acc.push_bind(__id_val);
                __acc.push_sql(::std::concat!(" RETURNING ", #column_list));
                let (__sql, __binds) = __acc.into_parts();
                let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                    __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
                let __raw_row = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_one_for_macros(
                    ctx, &__sql, &__params,
                )
                .await?;
                let row: Self = <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__raw_row)?;
                // The outbox payload reflects the DB-refreshed values
                // (triggers, column defaults) of the returned row. No-op for
                // non-events models.
                #emit_outbox_save
                // after_save runs AFTER the outbox emission and observes the
                // returned row: server-side defaults, triggers, and any
                // DB-bumped column values (hook sequence).
                #after_save_call
                // Enqueue on_commit cache invalidation. Captured by value;
                // pool-backed contexts warn + drop. L2 backend errors are
                // logged at `warn!` level — L1 is still correctly
                // invalidated; only L2 distribution failed.
                #invalidate_saved
                ::std::result::Result::Ok(row)
        }
    };
    let save_scoped = event_scoped(model_attrs.events, save_body_statements);
    // `self` is rehydrated from the returned row — and its Tracked fields
    // marked clean — only once every statement of the save has succeeded
    // (and, for an events model, its scope committed). A failed save leaves
    // the caller's value as it was, dirty flags included, so a retry sends
    // the same changes again.
    let save_guard = proxy_write_guard(model_attrs, "save");
    let save_body = quote! {
        async move {
            #save_guard
            let __djogi_saved: ::std::result::Result<Self, ::djogi::DjogiError> = {
                #save_scoped
            };
            let row = __djogi_saved?;
            *self = row;
            // `from_pg_row` builds Tracked fields clean already; the explicit
            // walk keeps the invariant if rehydration ever changes.
            #(#mark_clean_fragments)*
            ::std::result::Result::Ok(())
        }
    };

    // Hook dispatch wrapping the DELETE.
    // When `#[model(hooks)]` is set, `before_delete(&mut self, ctx)` runs
    // before the DELETE composes (may mutate the in-memory snapshot or
    // abort the whole operation by returning Err) and
    // `after_delete(&self, ctx)` runs after the outbox emission so the
    // hook can observe both the pre-delete snapshot AND the just-written
    // outbox row (hook sequence:
    // before_delete -> DELETE -> outbox -> after_delete -> on_commit drain).
    // Critical placement notes:
    // - `delete(self, ctx)` consumes `self`. To pass `&mut self` to
    // `before_delete`, the impl signature emits `mut self` instead of
    // `self` when hooks are enabled (Rust forbids shadowing the `self`
    // keyword with `let mut self = self;`, but `mut self` as a function
    // binding pattern is permitted and matches the trait declaration).
    // The `mut` binding is emitted ONLY when `hooks` is true so non-hook
    // models keep the original `self` binding and do not trip clippy's
    // `unused_mut` lint.
    // - `after_delete` takes `&self` (immutable re-borrow of the same
    // consumed-but-still-in-scope value). The DB row is gone; the
    // outbox row carries the canonical snapshot. v3 §D1 fixes the
    // after-hook receiver as `&self`, not `&mut self`.
    // For non-hooks models both branches collapse to empty `TokenStream`
    // (no `quote!` invocation) so opt-out paths emit zero codegen.
    //
    let (before_delete_call, after_delete_call) = if model_attrs.hooks {
        let before_delete_call = quote! {
            if let ::std::result::Result::Err(__djogi_hook_err) =
                <Self as ::djogi::__private::hooks::ModelHooks>::before_delete(
                    &mut self,
                    ctx,
                )
                .await
            {
                let _ = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__restore_auth_state_for_macros(
                    ctx, __djogi_auth_snapshot,
                )
                .await;
                return ::std::result::Result::Err(__djogi_hook_err);
            }
            #resync_tenant?;
        };
        (
            before_delete_call,
            quote! {
                let __djogi_hook_outcome =
                    <Self as ::djogi::__private::hooks::ModelHooks>::after_delete(
                        &self,
                        ctx,
                    )
                    .await;
                let __djogi_resync_outcome = #resync_tenant;
                __djogi_hook_outcome?;
                __djogi_resync_outcome?;
            },
        )
    } else {
        (TokenStream::new(), TokenStream::new())
    };

    // The `self` binding pattern in the `delete(...)` impl signature.
    // `mut self` only when hooks are enabled — otherwise `self` so non-
    // hook models do not trip clippy's `unused_mut` lint.
    let delete_self_pat = if model_attrs.hooks {
        quote! { mut self }
    } else {
        quote! { self }
    };

    let delete_statement = if model_attrs.events {
        quote! {
            // Zero rows deleted — the row was already gone — publishes no
            // event.
            if let ::std::option::Option::Some(__raw_deleted) =
                <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                    ctx, #delete_returning_row_sql, __params,
                )
                .await?
            {
                let __deleted =
                    <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__raw_deleted)?;
                ::djogi::outbox::emit_event(
                    ctx,
                    &__deleted,
                    ::djogi::outbox::OutboxAction::Delete,
                )
                .await?;
            }
        }
    } else {
        quote! {
            <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__execute_for_macros(
                ctx, #delete_sql, __params,
            )
            .await?;
        }
    };
    let delete_body_statements = quote! {
            #snapshot_auth_state_before_auto_set
            #auto_set_tenant
            // before_delete fires before the DELETE composes its parameter
            // slice. Returning Err short-circuits — no DELETE, no outbox row.
            #before_delete_call
            let __params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                #owned_pk_param,
            ];
            // The DELETE, and for an events model the outbox row carrying
            // the row the DELETE removed.
            #delete_statement
            // after_delete observes the consumed-but-still-in-scope `self`
            // (the DB row is gone; the outbox row carries the deleted
            // row by the time after_delete fires). Order is load-bearing:
            // an audit sink consuming the outbox sees the row before
            // after_delete's body runs.
            #after_delete_call
            // Enqueue on_commit cache invalidation.
            // Captured by value; pool-backed contexts warn + drop.
            // L2 backend errors are logged at `warn!` level — L1 is
            // still correctly invalidated; only L2 distribution
            // failed.
            #invalidate_deleted
            ::std::result::Result::Ok(())
    };
    let delete_scoped = event_scoped(model_attrs.events, delete_body_statements);
    let delete_guard = proxy_write_guard(model_attrs, "delete");
    let delete_body = quote! {
        async move {
            #delete_guard
            #delete_scoped
        }
    };

    // ── update_returning_pair / delete_returning bodies ──
    // Both methods are emitted for every pk-backed `#[model]` struct alongside
    // the existing five CRUD methods. The trait provides default
    // `unreachable!()` bodies so hand-rolled test Fake models need not change.
    // SQL construction:
    // - The RETURNING suffix is baked at macro-expansion time using the
    // already-built `column_list` slice (`framework_cols + user_col_names`),
    // mirroring `save()` / `delete()` which also bake their SQL at expansion.
    // - Projection aliases use short ordinal aliases (`o{idx}` / `n{idx}`) to
    // avoid PostgreSQL identifier-limit truncation, matching runtime builders.
    // - `FromJoinedPgRow` with prefix `"__djogi_old__"` / `"__djogi_new__"`
    // decodes the two sides.
    // Hook / outbox / cache sequencing:
    // - `update_returning_pair`: before_save → UPDATE RETURNING → decode pair
    // → outbox(pair.new) → after_save(pair.new) → on_commit cache.
    // - `delete_returning`: before_delete → DELETE RETURNING → decode deleted
    // → outbox(self) → after_delete(self) → on_commit cache.
    // Old snapshot comes from DB `OLD`; hook/outbox keep any
    // `before_delete` mutations on the in-memory instance.

    // Static RETURNING suffixes — built once at expansion time.
    let all_cols: Vec<&str> = framework_cols
        .iter()
        .copied()
        .chain(user_col_names.iter().map(|s| s.as_str()))
        .collect();
    let update_returning_suffix: String = build_old_new_returning_suffix(&all_cols, true);
    let delete_returning_suffix: String = build_old_new_returning_suffix(&all_cols, false);

    // `delete_returning` uses a single WHERE id = $1 SQL plus the OLD suffix.
    let delete_returning_sql =
        format!("DELETE FROM {table} WHERE id = $1{delete_returning_suffix}");

    // Hook aliases for update_returning_pair.
    // `before_save` is reused (same pre-write hook). `after_save` receives
    // `&pair.new` — the DB-returned post-image — not a stale `&*self`.
    let (before_urp_call, after_urp_call) = if model_attrs.hooks {
        let before_urp_call = quote! {
            if let ::std::result::Result::Err(__djogi_hook_err) =
                <Self as ::djogi::__private::hooks::ModelHooks>::before_save(
                    &mut self,
                    ctx,
                )
                .await
            {
                let _ = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__restore_auth_state_for_macros(
                    ctx, __djogi_auth_snapshot,
                )
                .await;
                return ::std::result::Result::Err(__djogi_hook_err);
            }
            #resync_tenant?;
        };
        (
            before_urp_call,
            // `after_save` takes `&pair.new`, not `&*self`.
            quote! {
                let __djogi_hook_outcome =
                    <Self as ::djogi::__private::hooks::ModelHooks>::after_save(
                        &__pair.new,
                        ctx,
                    )
                    .await;
                let __djogi_resync_outcome = #resync_tenant;
                __djogi_hook_outcome?;
                __djogi_resync_outcome?;
            },
        )
    } else {
        (TokenStream::new(), TokenStream::new())
    };

    // Hook aliases for delete_returning.
    let (before_drp_call, after_drp_call) = if model_attrs.hooks {
        let before_drp_call = quote! {
            if let ::std::result::Result::Err(__djogi_hook_err) =
                <Self as ::djogi::__private::hooks::ModelHooks>::before_delete(
                    &mut self,
                    ctx,
                )
                .await
            {
                let _ = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__restore_auth_state_for_macros(
                    ctx, __djogi_auth_snapshot,
                )
                .await;
                return ::std::result::Result::Err(__djogi_hook_err);
            }
            #resync_tenant?;
        };
        (
            before_drp_call,
            // `after_delete` takes `&self` — consumed instance after
            // `before_delete` hooks.
            quote! {
                let __djogi_hook_outcome =
                    <Self as ::djogi::__private::hooks::ModelHooks>::after_delete(
                        &self,
                        ctx,
                    )
                    .await;
                let __djogi_resync_outcome = #resync_tenant;
                __djogi_hook_outcome?;
                __djogi_resync_outcome?;
            },
        )
    } else {
        (TokenStream::new(), TokenStream::new())
    };

    // Outbox for delete_returning: emit Delete from the snapshot the
    // DELETE returned. A `before_delete` hook may mutate the in-memory
    // `self`, but those changes never reached the database, so they are not
    // part of the event.
    let emit_outbox_drp_delete = if model_attrs.events {
        quote! {
            ::djogi::outbox::emit_event(
                ctx,
                &__deleted,
                ::djogi::outbox::OutboxAction::Delete,
            ).await?;
        }
    } else {
        quote! {}
    };

    // self-binding pattern for delete_returning (mut self if hooks; self otherwise).
    let drp_self_pat = if model_attrs.hooks {
        quote! { mut self }
    } else {
        quote! { self }
    };

    // update_returning_pair body — non-versioned shape (Shape A).
    // Mirrors save() Shape A but decodes pair instead of rehydrating self.
    let update_returning_pair_body_shape_a = quote! {
            // `mut self` so before_save can take `&mut self`.
            #snapshot_auth_state_before_auto_set
            #auto_set_tenant
            #before_urp_call
            // Build the SET clause — same logic as save() Shape A.
            let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#save_acc_prefix);
            {
                let mut __first = true;
                #(#save_set_fragments)*
                if !__first { __acc.push_sql(", "); }
                __acc.push_sql("updated_at = now()");
            }
            __acc.push_sql(" WHERE id = ");
            let __id_val = self.id.clone();
            __acc.push_bind(__id_val);
            __acc.push_sql(#update_returning_suffix);
            let (__sql, __binds) = __acc.into_parts();
            let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
            match <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                ctx, &__sql, &__params,
            )
            .await? {
                ::std::option::Option::Some(__raw_row) => {
                    let __old = <Self as ::djogi::__private::pg::FromJoinedPgRow>::from_joined_pg_row(
                        &__raw_row, "__djogi_old__",
                    )?;
                    let __new = <Self as ::djogi::__private::pg::FromJoinedPgRow>::from_joined_pg_row(
                        &__raw_row, "__djogi_new__",
                    )?;
                    let __pair = ::djogi::query::ReturningPair { old: __old, new: __new };
                    // Outbox: post-image only (pair.new), same outbox schema as save().
                    #emit_outbox_returning_save?;
                    // Hooks: after_save receives pair.new (DB truth, not stale self).
                    #after_urp_call
                    // Cache invalidation: invalidate pair.new.id (same as save()).
                    #invalidate_pair_new
                    ::std::result::Result::Ok(__pair)
                }
                ::std::option::Option::None => {
                    ::std::result::Result::Err(::djogi::DjogiError::not_found(#table))
                }
            }
    };

    // update_returning_pair body — versioned shape (Shape B).
    // Mirrors save() Shape B: version predicate in WHERE, query_opt, LockConflict.
    let update_returning_pair_body_statements = if let Some((ver_ident, ver_col)) =
        &version_field_info
    {
        let ver_set = format!(", {ver_col} = {ver_col} + 1");
        let ver_where = format!(" AND {ver_col} = ");
        let ver_conflict_msg =
            format!("optimistic lock conflict: {ver_col} mismatch in table {table}");
        quote! {
                #snapshot_auth_state_before_auto_set
                #auto_set_tenant
                #before_urp_call
                let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#save_acc_prefix);
                {
                    let mut __first = true;
                    #(#save_set_fragments)*
                    if !__first { __acc.push_sql(", "); }
                    __acc.push_sql("updated_at = now()");
                    __acc.push_sql(#ver_set);
                }
                __acc.push_sql(" WHERE id = ");
                let __id_val = self.id.clone();
                __acc.push_bind(__id_val);
                __acc.push_sql(#ver_where);
                let __ver_val = self.#ver_ident.clone();
                __acc.push_bind(__ver_val);
                __acc.push_sql(#update_returning_suffix);
                let (__sql, __binds) = __acc.into_parts();
                let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                    __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
                match <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                    ctx, &__sql, &__params,
                )
                .await? {
                    ::std::option::Option::Some(__raw_row) => {
                        let __old = <Self as ::djogi::__private::pg::FromJoinedPgRow>::from_joined_pg_row(
                            &__raw_row, "__djogi_old__",
                        )?;
                        let __new = <Self as ::djogi::__private::pg::FromJoinedPgRow>::from_joined_pg_row(
                            &__raw_row, "__djogi_new__",
                        )?;
                        let __pair = ::djogi::query::ReturningPair { old: __old, new: __new };
                        #emit_outbox_returning_save?;
                        #after_urp_call
                        #invalidate_pair_new_versioned
                        ::std::result::Result::Ok(__pair)
                    }
                    ::std::option::Option::None => {
                        match <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                            ctx, #get_sql, &[#owned_pk_param],
                        )
                        .await?
                        {
                            ::std::option::Option::Some(_) => {
                                ::std::result::Result::Err(
                                    ::djogi::DjogiError::LockConflict(
                                        ::djogi::DbError::other(#ver_conflict_msg)
                                    )
                                )
                            }
                            ::std::option::Option::None => {
                                ::std::result::Result::Err(
                                    ::djogi::DjogiError::not_found(#table)
                                )
                            }
                        }
                    }
                }
        }
    } else {
        update_returning_pair_body_shape_a
    };
    let update_returning_pair_scoped =
        event_scoped(model_attrs.events, update_returning_pair_body_statements);
    let update_returning_pair_guard = proxy_write_guard(model_attrs, "update_returning_pair");
    let update_returning_pair_body = quote! {
        async move {
            #update_returning_pair_guard
            #update_returning_pair_scoped
        }
    };

    // delete_returning body.
    // Mirrors delete() but adds RETURNING WITH (OLD AS __djogi_old) and
    // returns the DB-returned snapshot instead of ().
    let delete_returning_body_statements = quote! {
            #snapshot_auth_state_before_auto_set
            #auto_set_tenant
            #before_drp_call
            let __params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                #owned_pk_param,
            ];
            match <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                ctx, #delete_returning_sql, __params,
            )
            .await? {
                ::std::option::Option::Some(__raw_row) => {
                    let __deleted = <Self as ::djogi::__private::pg::FromJoinedPgRow>::from_joined_pg_row(
                        &__raw_row, "__djogi_old__",
                    )?;
                    // Outbox: emit the DB snapshot the DELETE returned.
                    #emit_outbox_drp_delete
                    // Hooks: after_delete receives `self` (after outbox emission).
                    #after_drp_call
                    // Cache invalidation: invalidate the deleted row's id.
                    #invalidate_deleted_snapshot
                    ::std::result::Result::Ok(__deleted)
                }
                ::std::option::Option::None => {
                    ::std::result::Result::Err(::djogi::DjogiError::not_found(#table))
                }
            }
    };
    let delete_returning_scoped =
        event_scoped(model_attrs.events, delete_returning_body_statements);
    let delete_returning_guard = proxy_write_guard(model_attrs, "delete_returning");
    let delete_returning_body = quote! {
        async move {
            #delete_returning_guard
            #delete_returning_scoped
        }
    };

    let refresh_body = quote! {
        async move {
            #auto_set_tenant
            let __params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                #refresh_id_param,
            ];
            match <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                ctx, #get_sql, __params,
            )
            .await? {
                ::std::option::Option::Some(__row) => {
                    <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__row)
                }
                ::std::option::Option::None => {
                    ::std::result::Result::Err(::djogi::DjogiError::not_found(#table))
                }
            }
        }
    };

    // -------------------------------------------------------------------------
    // `create_with_id` — HeerId-only inherent method (form pre-generation).
    // Emitted as a separate `impl` block only for HeerId models. It is an
    // *inherent* method (not a trait method), so `pub async fn` is correct
    // no `impl Future + Send` RPITIT wrapper is needed; the compiler infers
    // `+ Send` from the executor's bound.
    // SQL: INSERT INTO {table} (id, {user_cols}) VALUES ($1, $2..$n+1)
    // ON CONFLICT (id) DO NOTHING RETURNING {column_list}
    // When the conflict fires nothing is written and RETURNING yields no
    // row; the method then reads the stored row the way `get` reads it and
    // returns that — never the caller's value, whose fields were not
    // written. An events model publishes its `Create` event only for the
    // insert; the conflict changes nothing and publishes nothing.
    // -------------------------------------------------------------------------
    let create_with_id_impl = if matches!(model_attrs.pk, PkStrategy::HeerId) {
        let insert_with_id_sql = if n_user == 0 {
            format!(
                "INSERT INTO {table} (id) VALUES ($1) ON CONFLICT (id) DO NOTHING RETURNING {column_list}"
            )
        } else {
            // id binds to $1; user fields shift by 1 → $2..$n_user+1
            let vals: Vec<String> = (2..=n_user + 1).map(|n| format!("${n}")).collect();
            let val_list = vals.join(", ");
            format!(
                "INSERT INTO {table} (id, {user_col_list}) VALUES ($1, {val_list}) ON CONFLICT (id) DO NOTHING RETURNING {column_list}"
            )
        };
        // A model without user fields binds nothing from `value`: the
        // database fills every column, so the value carries no data.
        let consume_fieldless_value = if n_user == 0 {
            quote! { let _ = value; }
        } else {
            TokenStream::new()
        };
        let create_with_id_statements = quote! {
            #consume_fieldless_value
            #auto_set_tenant
            let __id_i64: i64 = id.as_i64();
            // Widened-type temporaries (empty for direct-mapped types).
            #(#create_param_pre_decls)*
            let __params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                &__id_i64,
                #(#create_param_entries,)*
            ];
            let __maybe_row = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                ctx, #insert_with_id_sql, __params,
            )
            .await?;
            match __maybe_row {
                ::std::option::Option::Some(__raw) => {
                    let row = <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__raw)?;
                    #emit_outbox_create
                    ::std::result::Result::Ok(row)
                }
                ::std::option::Option::None => {
                    // The id is taken: return the stored row, read as
                    // `get` reads it. No event — nothing changed.
                    let __existing_params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                        &id as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync),
                    ];
                    match <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                        ctx, #get_sql, __existing_params,
                    )
                    .await? {
                        ::std::option::Option::Some(__raw) => {
                            <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__raw)
                        }
                        ::std::option::Option::None => {
                            ::std::result::Result::Err(::djogi::DjogiError::not_found(#table))
                        }
                    }
                }
            }
        };
        let create_with_id_scoped = event_scoped(model_attrs.events, create_with_id_statements);
        let create_with_id_guard = proxy_write_guard(model_attrs, "create_with_id");

        quote! {
            impl #impl_generics #name #ty_generics #where_clause {
                /// Insert a row using a pre-generated `HeerId`.
                /// Intended for the **form pre-generation pattern**: the application
                /// allocates an ID before the user submits a form (e.g. to embed it in
                /// a URL), then passes that same ID on submit. The underlying SQL uses
                /// `ON CONFLICT (id) DO NOTHING` so that duplicate submits do not
                /// produce a constraint-violation error.
                ///
                /// On conflict — a row with this id already exists, such as a
                /// resubmitted form — nothing is written and the method returns the
                /// **stored** row, read the way [`get`](::djogi::model::Model::get)
                /// reads it, rather than `value`: the second submission's fields were
                /// not written, so returning them would misreport what the database
                /// holds.
                ///
                /// For a `#[model(events)]` model the insert publishes exactly one
                /// `Create` event; a conflicting call publishes none.
                ///
                /// # Errors
                /// [`DjogiError::NotFound`](::djogi::DjogiError::NotFound) when the id
                /// is taken by a row this context cannot read — row-level security
                /// hides it, or it was deleted after the conflict. Database and codec
                /// errors from the insert or the read.
                pub async fn create_with_id(
                    ctx: &mut ::djogi::context::DjogiContext,
                    id: ::djogi::types::HeerId,
                    value: Self,
                ) -> ::std::result::Result<Self, ::djogi::DjogiError> {
                    #create_with_id_guard
                    #create_with_id_scoped
                }
            }
        }
    } else {
        quote! {}
    };

    // -------------------------------------------------------------------------
    // Task 7d — bulk methods (bulk_create / bulk_update / bulk_upsert).
    // Emitted as a separate inherent `impl` block. Scope: the three
    // Contract Decision #7 methods that operate on `Vec<Self>` or a
    // list of primary keys. `in_bulk` (PK-keyed fetch) stays on
    // `QuerySet<T>` — it is read-only and needs no per-model field
    // knowledge.
    // Zero-user-field edge case: `bulk_create` / `bulk_upsert` require
    // at least one user column. Emitting the placeholder "(.push_bind
    // nothing)" tuple produces `()` in SQL which Postgres rejects. We
    // emit a compile-time `unimplemented!` body for those models
    // callers can still use `create()` row-by-row.
    // -------------------------------------------------------------------------
    let bulk_insert_col_list = user_col_list.clone();

    // For `bulk_upsert`'s ON CONFLICT DO UPDATE SET — every user col
    // plus `updated_at = now()`. If the conflict key is itself a user
    // col, EXCLUDED.col is that same incoming value, so leaving it in
    // the SET list is semantically a no-op. Postgres accepts it.
    let bulk_upsert_set_list = if n_user == 0 {
        "updated_at = now()".to_string()
    } else {
        let mut parts: Vec<String> = user_col_names
            .iter()
            .map(|c| format!("{c} = EXCLUDED.{c}"))
            .collect();
        parts.push("updated_at = now()".to_string());
        parts.join(", ")
    };

    // Per-row bind tokens for bulk_create / bulk_upsert's VALUES tail.
    // Uses SqlAccumulator::push_bind for each field — emits a positional
    // `$n` placeholder and stores the bind value by move (fields come from
    // `rows.into_iter()` so each row is owned). Rows are comma-separated
    // via push_sql(", ") between iterations.
    // Zero-user-field branch never reaches this — n_user >= 1 gated by
    // the per-method body.
    // Per-row bind tokens for bulk_create / bulk_upsert's VALUES tail.
    // Uses per-field `push_bind_tokens` so widened types (u8/u16/u64/…)
    // emit the appropriate widening call before `__acc.push_bind`. Rows
    // come from `rows.into_iter()` so each `row` is an owned value;
    // `row.#field` moves the field out of the row, which is fine since
    // each row is consumed once per iteration.
    let per_row_binds: TokenStream = if n_user == 0 {
        quote! {}
    } else {
        let field_bind_stmts: Vec<TokenStream> = user_storage
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let ident = &f.ident;
                let push_stmt = f.push_bind(quote! { row.#ident }, true);
                if i == 0 {
                    quote! {
                        __acc.push_sql("(");
                        #push_stmt;
                    }
                } else {
                    quote! {
                        __acc.push_sql(", ");
                        #push_stmt;
                    }
                }
            })
            .collect();
        quote! {
            #(#field_bind_stmts)*
            __acc.push_sql(")");
        }
    };

    // Outbox emission for the bulk writes' rehydrated result rows: one event
    // per returned row, built from `&created` so the payloads are the
    // DB-truth snapshots (post-RETURNING), and written in batches. No-op for
    // non-events models.
    let emit_outbox_bulk = |action: TokenStream| {
        if model_attrs.events {
            quote! {
                {
                    let __event_rows: ::std::vec::Vec<&Self> = created.iter().collect();
                    ::djogi::outbox::emit_events_batch(ctx, &__event_rows, #action).await?;
                }
            }
        } else {
            TokenStream::new()
        }
    };
    let emit_outbox_bulk_create =
        emit_outbox_bulk(quote! { ::djogi::outbox::OutboxAction::Create });
    let emit_outbox_bulk_save = emit_outbox_bulk(quote! { ::djogi::outbox::OutboxAction::Save });

    // bulk_update's id bind — HeerId needs `.as_i64()` on each element,
    // RanjId / Serial bind directly. We route through `DjogiField::in_`
    // which takes `IntoIterator<Item = V>` where
    // `V: PartialEq + ToSql + Clone + Send + Sync + 'static`. HeerId /
    // RanjId / i32 (Serial) all satisfy the bind/clone surface, so the
    // same expression compiles for every pk_type. The root
    // `{Model}Fields` accessors return `DjogiField`; the
    // portable `.in_(ids)` produces a `PortablePredicate<Self>` that
    // `QuerySet::filter` accepts via `IntoQ<Self>` like every other
    // root predicate.
    // `Self::Pk` is already the right type at macro expansion time
    // (see `pk_type_tokens` above), so we can forward `ids` verbatim
    // into `.in_(ids)`.
    let bulk_update_guard = proxy_write_guard(model_attrs, "bulk_update");
    let bulk_create_guard = proxy_write_guard(model_attrs, "bulk_create");
    let bulk_upsert_guard = proxy_write_guard(model_attrs, "bulk_upsert");
    let bulk_update_impl = if n_user == 0 {
        // Pathological case: no user fields to update + `updated_at`
        // bumped via the existing `.update` emitter's implicit
        // handling. We still emit a usable `bulk_update` — it just
        // compiles down to an `UPDATE ... SET updated_at = now()`
        // across the id list.
        quote! {
            /// Bulk-update every row whose primary key is in `ids`.
            /// Equivalent to
            /// `Self::objects().filter(|f| f.id().in_(ids)).update(closure).execute(ctx)`.
            /// This method is sugar for the common "update these
            /// specific rows" pattern without the caller spelling out
            /// the filter chain.
            pub async fn bulk_update<F, A>(
                ctx: &mut ::djogi::context::DjogiContext,
                ids: ::std::vec::Vec<<Self as ::djogi::model::Model>::Pk>,
                closure: F,
            ) -> ::std::result::Result<u64, ::djogi::DjogiError>
            where
                F: ::std::ops::FnOnce(<Self as ::djogi::model::Model>::Fields) -> A,
                A: ::djogi::query::IntoAssignments<Self>,
            {
                #bulk_update_guard
                // Build and validate the statement before the empty-input
                // return, so a refused assignment fails for every input.
                let __empty = ids.is_empty();
                let __stmt = <Self as ::djogi::model::Model>::objects()
                    .filter(|f| f.id().in_(ids))
                    .update(closure);
                __stmt.__validate("bulk_update")?;
                if __empty { return ::std::result::Result::Ok(0); }
                __stmt.execute(ctx).await
            }
        }
    } else {
        quote! {
            /// Bulk-update every row whose primary key is in `ids`.
            /// One `UPDATE` round trip emitting
            /// `UPDATE <table> SET <assignments>, updated_at = now() WHERE id IN (...)`.
            /// Empty `ids` short-circuits to `Ok(0)` without SQL.
            /// Equivalent to the explicit chain
            /// `Self::objects().filter(|f| f.id().in_(ids)).update(closure).execute(ctx)`;
            /// this method is sugar for the common "update these
            /// specific rows" pattern.
            pub async fn bulk_update<F, A>(
                ctx: &mut ::djogi::context::DjogiContext,
                ids: ::std::vec::Vec<<Self as ::djogi::model::Model>::Pk>,
                closure: F,
            ) -> ::std::result::Result<u64, ::djogi::DjogiError>
            where
                F: ::std::ops::FnOnce(<Self as ::djogi::model::Model>::Fields) -> A,
                A: ::djogi::query::IntoAssignments<Self>,
            {
                #bulk_update_guard
                // Build and validate the statement before the empty-input
                // return, so a refused assignment fails for every input.
                let __empty = ids.is_empty();
                let __stmt = <Self as ::djogi::model::Model>::objects()
                    .filter(|f| f.id().in_(ids))
                    .update(closure);
                __stmt.__validate("bulk_update")?;
                if __empty { return ::std::result::Result::Ok(0); }
                __stmt.execute(ctx).await
            }
        }
    };

    // Per-row bind emission that prepends an explicit id bind ahead of
    // the user-column binds. Shared by the `bulk_create` dispatch
    // (for every PK kind except `Serial`) and by `bulk_upsert` (which
    // has always taken caller-supplied ids). Hoisted above both
    // emitters so the bulk_create path can reference it — TokenStream
    // interpolation is single-use but re-cloning the same source
    // definition keeps the emitted shapes byte-identical.
    // HeerId needs `.as_i64()` to encode as BIGINT; RanjId and i32 bind
    // as-is. Custom PKs delegate ToSql to the inner type, so `row.id`
    // binds directly — the macro-emitted impl handles the wire
    // encoding.
    let pk_bind_for_id_first = match &model_attrs.pk {
        PkStrategy::HeerId => quote! { __acc.push_bind(row.id.as_i64()); },
        PkStrategy::HeerIdDesc => quote! { __acc.push_bind(row.id.as_i64()); },
        PkStrategy::RanjId => quote! { __acc.push_bind(row.id); },
        PkStrategy::RanjIdDesc => quote! { __acc.push_bind(row.id); },
        PkStrategy::Serial => quote! { __acc.push_bind(row.id); },
        PkStrategy::None => unreachable!("handled by early return"),
        PkStrategy::Custom(_) => quote! { __acc.push_bind(row.id); },
    };
    let id_first_per_row_binds: TokenStream = if n_user == 0 {
        // Zero-user-field models never reach either bulk_create /
        // bulk_upsert via this path (they early-return with a
        // Validation error), but we still emit a stub expression so
        // quoting the tree is valid.
        quote! {}
    } else {
        // Like `per_row_binds` but with the PK bound first (`id` column).
        // Uses `push_bind_tokens` for each user field so widened types get
        // the appropriate shim.
        let user_field_bind_stmts: Vec<TokenStream> = user_storage
            .iter()
            .map(|f| {
                let ident = &f.ident;
                let push_stmt = f.push_bind(quote! { row.#ident }, true);
                quote! {
                    __acc.push_sql(", ");
                    #push_stmt;
                }
            })
            .collect();
        quote! {
            __acc.push_sql("(");
            #pk_bind_for_id_first
            #(#user_field_bind_stmts)*
            __acc.push_sql(")");
        }
    };

    // `bulk_create` dispatches on `pk_kind`.
    // The original emission inserted rows with per-row `DEFAULT` for `id`,
    // which forced Postgres to invoke `heerid_next()` / `ranjid_next()`
    // / custom `default_sql` once per row — N separate allocations per
    // batch. Now, every PK kind that implements `PrimaryKeyDbGen`
    // pre-allocates the full batch of ids in **one** round-trip through
    // `<T as PrimaryKeyDbGen>::generate_many(ctx, n)` and then issues
    // the INSERT with explicit `id` values.
    // `Serial` (`i32`) deliberately does not implement
    // `PrimaryKeyDbGen` — its sequence is per-row by construction, and
    // there is no bulk allocator to call. Serial models keep the
    // per-row-`DEFAULT` path; the generic dispatch arm is
    // unreachable for them.
    // `None` is handled by the early return at the top of `expand`, so
    // we never reach this block.
    // Every PK except Serial takes the pre-allocation path. The
    // upsert-shaped SQL (explicit `id` column + id-first per-row binds)
    // was already emitted for `bulk_upsert`; we reuse the same
    // `id_first_per_row_binds` / `insert_prefix_with_id` tokens here to
    // keep the two emitters structurally aligned.
    let pk_is_serial = matches!(model_attrs.pk, PkStrategy::Serial);
    let bulk_create_impl = if n_user == 0 {
        quote! {
            /// Not supported for zero-user-field models.
            /// A table with no non-framework columns cannot be bulk-
            /// inserted — the emitted SQL would be `INSERT INTO t ()
            /// VALUES ()` which Postgres rejects. Row-by-row
            /// [`create`](::djogi::model::Model::create) still works
            /// via the column's `DEFAULT`s.
            #[doc(hidden)]
            pub async fn bulk_create(
                _ctx: &mut ::djogi::context::DjogiContext,
                _rows: ::std::vec::Vec<Self>,
            ) -> ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError> {
                ::std::result::Result::Err(::djogi::DjogiError::Validation(
                    "bulk_create requires at least one non-framework column".to_string()
                ))
            }
        }
    } else if pk_is_serial {
        // `pk = Serial` keeps the per-row `DEFAULT` path — the
        // underlying `INTEGER` sequence is not bulk-allocatable and
        // `i32` deliberately does not implement `PrimaryKeyDbGen`.
        let insert_prefix = format!("INSERT INTO {table} ({bulk_insert_col_list}) VALUES ");
        let bulk_returning_suffix = format!(" RETURNING {column_list}");
        let serial_bulk_create_statements = quote! {
                #auto_set_tenant
                let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#insert_prefix);
                {
                    let mut __first = true;
                    for row in rows.into_iter() {
                        if __first { __first = false; } else { __acc.push_sql(", "); }
                        #per_row_binds
                    }
                }
                __acc.push_sql(#bulk_returning_suffix);
                let (__sql, __binds) = __acc.into_parts();
                let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                    __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
                let __raw_rows = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_all_for_macros(
                    ctx, &__sql, &__params,
                )
                .await?;
                let created: ::std::vec::Vec<Self> = __raw_rows
                    .iter()
                    .map(|r| <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(r))
                    .collect::<::std::result::Result<::std::vec::Vec<Self>, _>>()?;
                #emit_outbox_bulk_create
                ::std::result::Result::Ok(created)
        };
        let serial_bulk_create_scoped =
            event_scoped(model_attrs.events, serial_bulk_create_statements);
        quote! {
            /// Bulk-insert every row in `rows` and return the rehydrated
            /// results.
            /// `pk = Serial` models insert with per-row `DEFAULT` on
            /// `id` — Postgres advances the backing sequence once per
            /// row, exactly as row-by-row [`create`] does. There is no
            /// bulk-allocation path for `Serial` because the sequence
            /// is owned by the database and has no `generate_many`
            /// primitive.
            /// Empty `rows` short-circuits to `Ok(Vec::new())` without
            /// SQL — an empty `VALUES ()` clause is invalid Postgres.
            pub async fn bulk_create(
                ctx: &mut ::djogi::context::DjogiContext,
                rows: ::std::vec::Vec<Self>,
            ) -> ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError> {
                #bulk_create_guard
                if rows.is_empty() {
                    return ::std::result::Result::Ok(::std::vec::Vec::new());
                }
                #serial_bulk_create_scoped
            }
        }
    } else {
        // Every other PK kind — HeerId / HeerIdDesc / RanjId /
        // RanjIdDesc / custom DB-gen — takes the pre-allocation path.
        // The insert prefix lists `id` first so the per-row tuple
        // provides an explicit id bind ahead of the user-column binds.
        let insert_prefix_with_id =
            format!("INSERT INTO {table} (id, {bulk_insert_col_list}) VALUES ");
        let bulk_returning_suffix = format!(" RETURNING {column_list}");
        let prealloc_bulk_create_statements = quote! {
                #auto_set_tenant
                // Pre-allocate N ids in one round trip. The allocated
                // ids are written onto each row's `id` field in order,
                // overwriting whatever sentinel / caller-supplied value
                // was there.
                let __n = rows.len();
                let __ids = <#pk_type_tokens as ::djogi::primary_key::PrimaryKeyDbGen>::generate_many(
                    ctx,
                    __n,
                ).await?;
                // Length-check before the zip. Built-ins uphold the
                // `len() == n` contract by construction, but custom PKs
                // drive the batch via user-supplied SQL (or a synthesised
                // `SELECT … FROM generate_series(1, $1)` when only
                // `default_sql` is set), and either can legally return
                // fewer rows. Zipping silently would leave trailing rows
                // pointing at stale sentinel ids and the INSERT would
                // commit duplicates or nulls. Fail loudly instead.
                if __ids.len() != __n {
                    return ::std::result::Result::Err(::djogi::DjogiError::Db(
                        ::djogi::DbError::other(::std::format!(
                            "bulk_create: PrimaryKeyDbGen::generate_many returned {} ids for n={}",
                            __ids.len(),
                            __n
                        )),
                    ));
                }
                for (row, id) in rows.iter_mut().zip(__ids.into_iter()) {
                    row.id = id;
                }
                let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#insert_prefix_with_id);
                {
                    let mut __first = true;
                    for row in rows.into_iter() {
                        if __first { __first = false; } else { __acc.push_sql(", "); }
                        #id_first_per_row_binds
                    }
                }
                __acc.push_sql(#bulk_returning_suffix);
                let (__sql, __binds) = __acc.into_parts();
                let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                    __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
                let __raw_rows = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_all_for_macros(
                    ctx, &__sql, &__params,
                )
                .await?;
                let created: ::std::vec::Vec<Self> = __raw_rows
                    .iter()
                    .map(|r| <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(r))
                    .collect::<::std::result::Result<::std::vec::Vec<Self>, _>>()?;
                #emit_outbox_bulk_create
                ::std::result::Result::Ok(created)
        };
        let prealloc_bulk_create_scoped =
            event_scoped(model_attrs.events, prealloc_bulk_create_statements);
        quote! {
            /// Bulk-insert every row in `rows` and return the rehydrated
            /// results.
            /// Two round trips per call: one
            /// `<Self::Pk as PrimaryKeyDbGen>::generate_many(ctx, n)`
            /// to pre-allocate every row's primary key, followed by the
            /// main
            /// `INSERT INTO <table> (id, <user-cols>) VALUES (...) RETURNING <column_list>`.
            /// The pre-allocation round trip replaces N separate
            /// per-row `DEFAULT` calls with a single batched
            /// `generate_ids` / `generate_ranjids` / custom `bulk_sql`
            /// invocation — a hard scalability win on tables larger
            /// than a few hundred rows.
            /// Caller-supplied `row.id` values are overwritten by the
            /// pre-allocated ids. Row-by-row [`create`] is the
            /// escape hatch when a specific id must be preserved;
            /// [`bulk_upsert`] also preserves caller-supplied ids by
            /// construction.
            /// Empty `rows` short-circuits to `Ok(Vec::new())` without
            /// SQL — an empty `VALUES ()` clause is invalid Postgres.
            /// Postgres caps bound parameters at 65_535. With `N` user
            /// columns per model plus the `id` column, the effective
            /// cap is `65_535 / (N + 1)` rows per call. Chunk larger
            /// batches at the call site.
            /// When the model has `#[model(events)]`, outbox rows are
            /// written per inserted row **after** rehydration (so the
            /// outbox payload reflects DB-truth column defaults and
            /// trigger mutations). Runs inside the caller's
            /// transaction / atomic scope when `ctx` holds one.
            pub async fn bulk_create(
                ctx: &mut ::djogi::context::DjogiContext,
                mut rows: ::std::vec::Vec<Self>,
            ) -> ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError> {
                #bulk_create_guard
                if rows.is_empty() {
                    return ::std::result::Result::Ok(::std::vec::Vec::new());
                }
                #prealloc_bulk_create_scoped
            }
        }
    };

    let bulk_upsert_impl = if n_user == 0 {
        quote! {
            /// Not supported for zero-user-field models.
            /// See [`bulk_create`] for the rationale — upsert emits
            /// the same `INSERT INTO t (...) VALUES (...)` prefix
            /// which is empty-clause-invalid for zero-user-field
            /// tables.
            #[doc(hidden)]
            pub async fn bulk_upsert(
                _ctx: &mut ::djogi::context::DjogiContext,
                _rows: ::std::vec::Vec<Self>,
                _conflict_cols: &[&'static str],
            ) -> ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError> {
                ::std::result::Result::Err(::djogi::DjogiError::Validation(
                    "bulk_upsert requires at least one non-framework column".to_string()
                ))
            }
        }
    } else {
        let insert_prefix = format!("INSERT INTO {table} (id, {bulk_insert_col_list}) VALUES ");
        let do_update_set_clause =
            format!(" DO UPDATE SET {bulk_upsert_set_list} RETURNING {column_list}");
        let bulk_upsert_statements = quote! {
                #auto_set_tenant

                let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#insert_prefix);
                {
                    let mut __first = true;
                    for row in rows.into_iter() {
                        if __first { __first = false; } else { __acc.push_sql(", "); }
                        #id_first_per_row_binds
                    }
                }
                __acc.push_sql(" ON CONFLICT (");
                {
                    let mut __first = true;
                    for col in conflict_cols {
                        if __first { __first = false; } else { __acc.push_sql(", "); }
                        __acc.push_sql(*col);
                    }
                }
                __acc.push_sql(")");
                __acc.push_sql(#do_update_set_clause);
                let (__sql, __binds) = __acc.into_parts();
                let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                    __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
                let __raw_rows = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_all_for_macros(
                    ctx, &__sql, &__params,
                )
                .await?;
                let created: ::std::vec::Vec<Self> = __raw_rows
                    .iter()
                    .map(|r| <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(r))
                    .collect::<::std::result::Result<::std::vec::Vec<Self>, _>>()?;
                // Upsert outbox policy: emit a Save event per returned
                // row — the caller does not tell us whether each row
                // was inserted or updated, and "Save" is the
                // action-agnostic variant. Consumers that need
                // fine-grained distinction can read the row's
                // `created_at == updated_at` tautology from the payload.
                #emit_outbox_bulk_save
                ::std::result::Result::Ok(created)
        };
        let bulk_upsert_scoped = event_scoped(model_attrs.events, bulk_upsert_statements);

        // `id_first_per_row_binds` (hoisted above `bulk_create_impl`)
        // emits the id-first per-row tuple bindings — same shape
        // `bulk_create` uses after `PrimaryKeyDbGen::generate_many`.

        quote! {
            /// Bulk-upsert — `INSERT ... ON CONFLICT (<cols>) DO UPDATE SET ...`.
            /// Inserts every row in `rows`; on conflict against the
            /// `conflict_cols` key, updates every user field plus
            /// `updated_at = now()` with the incoming values
            /// (`EXCLUDED.*`). Returns the rehydrated rows
            /// `RETURNING <column_list>` emits one row per input
            /// regardless of whether it was inserted or updated.
            /// `conflict_cols` must reference real columns of this
            /// model (framework or user). Unknown names return
            /// [`DjogiError::Validation`] without a round trip — this
            /// closes the SQL-injection vector from arbitrary
            /// `&'static str` input.
            /// Empty `rows` short-circuits to `Ok(Vec::new())` without
            /// SQL. Empty `conflict_cols` returns
            /// [`DjogiError::Validation`] — `ON CONFLICT ()` is
            /// invalid SQL.
            /// Callers upserting with pre-allocated primary keys must
            /// call `<HeerId as djogi::primary_key::PrimaryKeyDbGen>::generate_many(&mut ctx, n)`
            /// up front — row.id is inserted verbatim, no column default fires.
            pub async fn bulk_upsert(
                ctx: &mut ::djogi::context::DjogiContext,
                rows: ::std::vec::Vec<Self>,
                conflict_cols: &[&'static str],
            ) -> ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError> {
                // One preflight for every bulk upsert: a non-empty
                // conflict target naming only declared, non-encrypted
                // columns. Runs before the empty-input return and the
                // tenant statement, and closes the arbitrary-string
                // SQL-injection path for `conflict_cols`.
                #bulk_upsert_guard
                ::djogi::__private::query::__bulk_upsert_preflight::<Self>(
                    "bulk_upsert",
                    conflict_cols,
                )?;
                if rows.is_empty() {
                    return ::std::result::Result::Ok(::std::vec::Vec::new());
                }
                #bulk_upsert_scoped
            }
        }
    };

    // -------------------------------------------------------------------------
    // idempotency_key consumer wiring.
    // `create_or_find` + `bulk_upsert_by_descriptor` are emitted for
    // every model. When `#[model(idempotency_key = "col")]` is set
    // they produce real upsert-on-idempotency-key semantics; when the
    // attribute is absent, they produce stub bodies that return
    // `DjogiError::MissingIdempotencyKey` at runtime — pointing
    // callers at the attribute they need to add.
    // The attribute value is validated in `attrs.rs` to be a plain
    // ASCII identifier, so embedding `#idempotency_key` into the SQL
    // is safe (no quote injection surface).
    // Zero-user-field models emit the stub even when the attribute is
    // set — the underlying bulk_upsert / create SQL is not emittable
    // for zero-user-field models, so consumer wiring cannot deliver
    // the advertised semantics. Same policy as bulk_create /
    // bulk_upsert above.
    // -------------------------------------------------------------------------
    let idempotency_methods_impl = match (&model_attrs.idempotency_key, n_user) {
        // Attribute set + at least one user column: real methods.
        (Some(key_str), n) if n > 0 => {
            // The key names a column; member access needs the field's Rust
            // identifier (raw `r#` prefix kept) and SQL needs its canonical
            // column name.
            let Some(key_field) = storage.user_column(key_str) else {
                let msg = format!(
                    "`idempotency_key = \"{key_str}\"` does not name a field of this model"
                );
                return syn::Error::new_spanned(name, msg).to_compile_error();
            };
            let key_ident = &key_field.ident;
            let key_col = key_field.column.as_str();
            let insert_or_nothing_sql = {
                let placeholders: Vec<String> = (1..=n_user).map(|i| format!("${i}")).collect();
                let ph_list = placeholders.join(", ");
                format!(
                    "INSERT INTO {table} ({user_col_list}) VALUES ({ph_list}) \
                     ON CONFLICT ({key_col}) DO NOTHING RETURNING {column_list}"
                )
            };
            let select_by_key_sql =
                format!("SELECT {column_list} FROM {table} WHERE {key_col} = $1 LIMIT 1");

            // The `create_or_find` outbox emission policy — fire the
            // Create event only when the insert actually inserted a
            // row. Skipped on the "found existing row" branch so the
            // outbox reflects the DB-truth "what changed". Non-events
            // models emit nothing.
            let create_or_find_outbox = if model_attrs.events {
                quote! {
                    ::djogi::outbox::emit_event(
                        ctx,
                        &__row,
                        ::djogi::outbox::OutboxAction::Create,
                    ).await?;
                }
            } else {
                quote! {}
            };

            // ── Bind shims for the INSERT params ────────────────────────────
            // Route every user field through `create_param_tokens` so widened
            // types (i8/u8 → i16, u16 → i32, u32 → i64, u64 → Decimal) get
            // the correct SQL wire type and encrypted-at-rest fields bind
            // their codec-encoded value — the same shims `create` /
            // `create_with_id` use. Binding the raw field values directly
            // sends the wrong wire type for narrow or unsigned integer fields
            // and the plaintext for encrypted fields.
            // Mirrors the pattern in the `create_body` section above: each
            // widened or encoded field gets a named `let __bind_N = …` pre-
            // declaration, and the slice entry references that binding. Direct
            // types emit an empty pre-declaration and bind the field value
            // inline.
            let (cof_insert_pre_decls, cof_insert_entries): (Vec<TokenStream>, Vec<TokenStream>) =
                user_storage
                    .iter()
                    .enumerate()
                    .map(|(slot, f)| {
                        let ident = &f.ident;
                        f.slice_param(quote! { row.#ident }, slot)
                    })
                    .unzip();

            // ── Bind shim for the fallback SELECT key param ──────────────────
            // The fallback SELECT after an ON CONFLICT hit binds the
            // idempotency key value as `$1`, through the key field's own
            // storage record so a widened key type binds its wire type. An
            // encrypted-at-rest field cannot be the idempotency key (rejected
            // at expansion by `protected::validate_encrypted_field_roles` —
            // randomized ciphertext never matches the `ON CONFLICT` target or
            // this equality lookup), so the key always binds its plain value.
            let (cof_key_pre_decl, cof_key_entry) =
                key_field.slice_param(quote! { row.#key_ident }, 0);

            let create_or_find_statements = quote! {
                    #auto_set_tenant
                    // Widened-type temporaries (empty for direct-mapped types).
                    // Must be declared before the slice literal so the borrows
                    // live long enough.
                    #(#cof_insert_pre_decls)*
                    let __insert_params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                        #(#cof_insert_entries,)*
                    ];
                    let __maybe_inserted = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_opt_for_macros(
                        ctx, #insert_or_nothing_sql, __insert_params,
                    )
                    .await?;
                    match __maybe_inserted {
                        ::std::option::Option::Some(__raw) => {
                            let __row = <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__raw)?;
                            #create_or_find_outbox
                            ::std::result::Result::Ok((__row, true))
                        }
                        ::std::option::Option::None => {
                            // Conflict fired — re-SELECT the
                            // existing row by the idempotency key.
                            // The key-field value comes from the
                            // caller's `row` input (unchanged across
                            // the insert attempt). Widened-type
                            // temporary for the key field (empty for
                            // direct-mapped key types).
                            #cof_key_pre_decl
                            let __select_params: &[&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)] = &[
                                #cof_key_entry,
                            ];
                            let __raw = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_one_for_macros(
                                ctx, #select_by_key_sql, __select_params,
                            )
                            .await?;
                            let existing = <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(&__raw)?;
                            ::std::result::Result::Ok((existing, false))
                        }
                    }
            };
            let create_or_find_scoped = event_scoped(model_attrs.events, create_or_find_statements);
            let create_or_find_guard = proxy_write_guard(model_attrs, "create_or_find");

            quote! {
                /// Idempotent create — insert a row keyed off the
                /// descriptor's `idempotency_key` attribute, or
                /// return the existing row when the key conflicts.
                /// Shape:
                /// `INSERT INTO <table> (<user-cols>) VALUES ($1,...)
                /// ON CONFLICT (<key>) DO NOTHING RETURNING <column_list>`.
                /// On empty RETURNING (the "key already existed"
                /// branch) the method re-SELECTs the existing row by
                /// `<key> = row.<key>` and returns `(existing, false)`.
                /// New rows return `(inserted, true)`.
                /// When the model does **not** declare
                /// `#[model(idempotency_key = "...")]`, this method
                /// emits [`DjogiError::MissingIdempotencyKey`] at
                /// runtime pointing at the attribute that must be
                /// added. Emitting the stub (rather than hiding the
                /// method behind a cfg flag) keeps the API shape
                /// uniform across models and surfaces the missing
                /// attribute eagerly when a consumer expects it.
                /// When `#[model(events)]` is also set, only the
                /// **newly-inserted** branch emits an outbox row
                /// the "found existing" branch reflects no state
                /// change.
                pub async fn create_or_find(
                    ctx: &mut ::djogi::context::DjogiContext,
                    row: Self,
                ) -> ::std::result::Result<(Self, bool), ::djogi::DjogiError> {
                    #create_or_find_guard
                    #create_or_find_scoped
                }

                /// Bulk-upsert keyed off the descriptor's
                /// `idempotency_key` attribute.
                /// Thin wrapper over [`bulk_upsert`] that passes the
                /// declared idempotency-key column as the sole ON
                /// CONFLICT target. Returns
                /// [`DjogiError::MissingIdempotencyKey`] at runtime
                /// if the attribute is not set.
                pub async fn bulk_upsert_by_descriptor(
                    ctx: &mut ::djogi::context::DjogiContext,
                    rows: ::std::vec::Vec<Self>,
                ) -> ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError> {
                    Self::bulk_upsert(ctx, rows, &[#key_col]).await
                }
            }
        }
        // Attribute NOT set, or zero-user-field model: stub bodies
        // that return the missing-attribute error.
        _ => {
            let type_name_str = name.to_string();
            quote! {
                /// Idempotent create — requires
                /// `#[model(idempotency_key = "...")]` on the model.
                /// Emits [`DjogiError::MissingIdempotencyKey`] at
                /// runtime for models that haven't declared the
                /// attribute. See the variant's rustdoc for the
                /// remediation pointer.
                pub async fn create_or_find(
                    _ctx: &mut ::djogi::context::DjogiContext,
                    _row: Self,
                ) -> ::std::result::Result<(Self, bool), ::djogi::DjogiError> {
                    ::std::result::Result::Err(
                        ::djogi::DjogiError::missing_idempotency_key(#type_name_str),
                    )
                }

                /// Bulk-upsert by descriptor — requires
                /// `#[model(idempotency_key = "...")]`.
                /// Same stub semantics as
                /// [`create_or_find`]: runtime error pointing at
                /// the missing attribute.
                pub async fn bulk_upsert_by_descriptor(
                    _ctx: &mut ::djogi::context::DjogiContext,
                    _rows: ::std::vec::Vec<Self>,
                ) -> ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError> {
                    ::std::result::Result::Err(
                        ::djogi::DjogiError::missing_idempotency_key(#type_name_str),
                    )
                }
            }
        }
    };

    let bulk_methods_impl = quote! {
        impl #impl_generics #name #ty_generics #where_clause {
            #bulk_create_impl
            #bulk_update_impl
            #bulk_upsert_impl
            #idempotency_methods_impl
        }
    };

    // -------------------------------------------------------------------------
    // `_insecurely` suffix methods.
    // Emitted ONLY when `#[model(tenant_key = "...")]` is declared. For every
    // other model this block is empty — no inherent methods, no associated
    // items, no compile-time surface at all.
    // ## Bypass mechanism
    // RLS, when the adopter has applied a policy (no migration does,
    // djogi#610), is enforced by Postgres. `SET LOCAL row_security = off`
    // does **not** skip a policy: a statement the policy would filter fails
    // instead. Only roles that already bypass RLS see every row.
    // ## `#[track_caller]` + caller capture
    // For async methods we use the "sync wrapper returns impl Future" pattern:
    // #[track_caller]
    // pub fn method_insecurely(...) -> impl Future<...> {
    // let __caller = ::std::panic::Location::caller();
    // async move {
    // ::djogi::__private::tracing::warn!(..., caller = %__caller, ...);
    // ...
    // }
    // }
    // `Location::caller()` is resolved in the sync preamble so it reflects the
    // user's call site, not an internal async-block location. The outer `fn`
    // carries `#[track_caller]` so Rust traces through it during resolution.
    // ## `objects_insecurely` (sync)
    // Returns `Self::objects()` — an unexecuted lazy QuerySet. The bypass
    // (`SET LOCAL row_security = off`) cannot be issued here because there is no
    // context at queryset-construction time; it fires later when a terminal
    // method (`.fetch_all(ctx)`, etc.) runs. The caller must issue
    // `ctx.raw_execute("SET LOCAL row_security = off", &[]).await?` inside an
    // `atomic()` scope before calling the terminal method. This limitation is
    // documented in the method's rustdoc.
    // ## Path routing
    // `tracing::warn!` routes through `::djogi::__private::tracing::warn!`
    // same convention as `inventory`, `postgres_types`, and `futures` in this
    // file.
    // ## `bulk_update_insecurely` bound divergence vs `bulk_update`
    // `bulk_update` is a plain `async fn` where the compiler infers Send / 'ctx
    // on the captured closure. `bulk_update_insecurely` cannot use `async fn`
    // because `#[track_caller]` does not reflect the user's call site across
    // an `async fn` boundary — we must use the sync-wrapper + `impl Future +
    // Send + 'ctx` shape. That return type forces `F: Send + 'ctx` on the
    // captured closure. `A` is only the return type of `F` and never lives
    // inside the captured future, so it stays unbounded — matching
    // `bulk_update`'s shape for that parameter. The emitted rustdoc spells
    // out this rationale so users who hit an unexpected bound error at the
    // call site can see why the two methods diverge.
    // -------------------------------------------------------------------------
    let model_name_str = name.to_string();
    let bulk_create_insecurely_guard = proxy_write_guard(model_attrs, "bulk_create_insecurely");
    let bulk_upsert_insecurely_guard = proxy_write_guard(model_attrs, "bulk_upsert_insecurely");
    let create_insecurely_guard = proxy_write_guard(model_attrs, "create_insecurely");
    let save_insecurely_guard = proxy_write_guard(model_attrs, "save_insecurely");
    let delete_insecurely_guard = proxy_write_guard(model_attrs, "delete_insecurely");
    let delete_returning_insecurely_guard =
        proxy_write_guard(model_attrs, "delete_returning_insecurely");
    let update_returning_pair_insecurely_guard =
        proxy_write_guard(model_attrs, "update_returning_pair_insecurely");
    let bulk_update_insecurely_guard = proxy_write_guard(model_attrs, "bulk_update_insecurely");
    let insecurely_impl = if model_attrs.tenant_key.is_some() {
        // Bulk insert prefix / returning suffix reuse the values already computed.
        let insecure_bulk_insert_prefix =
            format!("INSERT INTO {table} ({bulk_insert_col_list}) VALUES ");
        let insecure_bulk_returning_suffix = format!(" RETURNING {column_list}");

        // The insecure bulk writes publish the same events as their ordinary
        // counterparts, inside the same event scope.
        let insecure_bulk_create_statements = quote! {
                        #auto_set_tenant
                        let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#insecure_bulk_insert_prefix);
                        {
                            let mut __first = true;
                            for row in rows.into_iter() {
                                if __first { __first = false; } else { __acc.push_sql(", "); }
                                #per_row_binds
                            }
                        }
                        __acc.push_sql(#insecure_bulk_returning_suffix);
                        let (__sql, __binds) = __acc.into_parts();
                        let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                            __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
                        let __raw_rows = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_all_for_macros(
                            ctx, &__sql, &__params,
                        )
                        .await?;
                        let created: ::std::vec::Vec<Self> = __raw_rows
                            .iter()
                            .map(|r| <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(r))
                            .collect::<::std::result::Result<::std::vec::Vec<Self>, _>>()?;
                        #emit_outbox_bulk_create
                        ::std::result::Result::Ok(created)
        };
        let insecure_bulk_create_scoped =
            event_scoped(model_attrs.events, insecure_bulk_create_statements);

        // --- bulk_create_insecurely (n_user == 0: error; n_user > 0: real body) ---
        let bulk_create_insecurely_body = if n_user == 0 {
            quote! {
                /// Not supported for zero-user-field models.
                /// A zero-user-field table has no non-framework columns — emitting
                /// `INSERT INTO t () VALUES ()` is invalid SQL. Use
                /// [`create_insecurely`] row-by-row instead.
                /// The `_insecurely` suffix does not mean row-level security is bypassed:
                /// `SET LOCAL row_security = off` makes a filtered statement fail for a
                /// role subject to a policy.
                #[track_caller]
                pub fn bulk_create_insecurely(
                    _ctx: &mut ::djogi::context::DjogiContext,
                    _rows: ::std::vec::Vec<Self>,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError>,
                > + ::std::marker::Send {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "bulk_create_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #bulk_create_insecurely_guard
                        ::std::result::Result::Err(::djogi::DjogiError::Validation(
                            "bulk_create_insecurely requires at least one non-framework column".to_string()
                        ))
                    }
                }
            }
        } else {
            quote! {
                /// Bulk-insert rows.
                /// One `INSERT` round trip; framework columns are populated by column
                /// defaults. For a `#[model(events)]` model, publishes one `Create` event per
                /// inserted row, exactly as `bulk_create` does.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn bulk_create_insecurely<'ctx>(
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                    rows: ::std::vec::Vec<Self>,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError>,
                > + ::std::marker::Send + 'ctx {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "bulk_create_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #bulk_create_insecurely_guard
                        ::djogi::__bypass::RawAccessExt::raw_execute(ctx, "SET LOCAL row_security = off", &[]).await?;
                        if rows.is_empty() {
                            return ::std::result::Result::Ok(::std::vec::Vec::new());
                        }
                        #insecure_bulk_create_scoped
                    }
                }
            }
        };

        // --- bulk_upsert_insecurely (n_user == 0: error; n_user > 0: real body) ---
        let bulk_upsert_insecurely_body = if n_user == 0 {
            quote! {
                /// Not supported for zero-user-field models.
                /// See [`bulk_create_insecurely`] for the rationale.
                /// The `_insecurely` suffix does not mean row-level security is bypassed;
                /// see [`bulk_create_insecurely`].
                #[doc(hidden)]
                #[track_caller]
                pub fn bulk_upsert_insecurely(
                    _ctx: &mut ::djogi::context::DjogiContext,
                    _rows: ::std::vec::Vec<Self>,
                    _conflict_cols: &[&'static str],
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError>,
                > + ::std::marker::Send {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "bulk_upsert_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #bulk_upsert_insecurely_guard
                        ::std::result::Result::Err(::djogi::DjogiError::Validation(
                            "bulk_upsert_insecurely requires at least one non-framework column".to_string()
                        ))
                    }
                }
            }
        } else {
            let insecure_upsert_prefix =
                format!("INSERT INTO {table} (id, {bulk_insert_col_list}) VALUES ");
            let insecure_do_update =
                format!(" DO UPDATE SET {bulk_upsert_set_list} RETURNING {column_list}");

            // Per-row binds for the upsert path (same shape as
            // `id_first_per_row_binds`). Uses `push_bind_tokens` for
            // user fields so widened types get the appropriate shim.
            let insecure_upsert_per_row_binds: TokenStream = {
                let pk_bind = match &model_attrs.pk {
                    PkStrategy::HeerId => quote! { __acc.push_bind(row.id.as_i64()); },
                    PkStrategy::HeerIdDesc => quote! { __acc.push_bind(row.id.as_i64()); },
                    PkStrategy::RanjId => quote! { __acc.push_bind(row.id); },
                    PkStrategy::RanjIdDesc => quote! { __acc.push_bind(row.id); },
                    PkStrategy::Serial => quote! { __acc.push_bind(row.id); },
                    PkStrategy::None => unreachable!("handled by early return"),
                    PkStrategy::Custom(_) => quote! { __acc.push_bind(row.id); },
                };
                let uf_bind_stmts: Vec<TokenStream> = user_storage
                    .iter()
                    .map(|f| {
                        let ident = &f.ident;
                        let push_stmt = f.push_bind(quote! { row.#ident }, true);
                        quote! {
                            __acc.push_sql(", ");
                            #push_stmt;
                        }
                    })
                    .collect();
                quote! {
                    __acc.push_sql("(");
                    #pk_bind
                    #(#uf_bind_stmts)*
                    __acc.push_sql(")");
                }
            };

            let insecure_bulk_upsert_statements = quote! {
                        #auto_set_tenant
                        let mut __acc = ::djogi::__private::pg::SqlAccumulator::new(#insecure_upsert_prefix);
                        {
                            let mut __first = true;
                            for row in rows.into_iter() {
                                if __first { __first = false; } else { __acc.push_sql(", "); }
                                #insecure_upsert_per_row_binds
                            }
                        }
                        __acc.push_sql(" ON CONFLICT (");
                        {
                            let mut __first = true;
                            for col in conflict_cols {
                                if __first { __first = false; } else { __acc.push_sql(", "); }
                                __acc.push_sql(*col);
                            }
                        }
                        __acc.push_sql(")");
                        __acc.push_sql(#insecure_do_update);
                        let (__sql, __binds) = __acc.into_parts();
                        let __params: ::std::vec::Vec<&(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)> =
                            __binds.iter().map(|b| b.as_ref() as &(dyn ::djogi::__private::postgres_types::ToSql + ::core::marker::Sync)).collect();
                        let __raw_rows = <::djogi::DjogiContext as ::djogi::__private::MacroSupportExt>::__query_all_for_macros(
                            ctx, &__sql, &__params,
                        )
                        .await?;
                        let created: ::std::vec::Vec<Self> = __raw_rows
                            .iter()
                            .map(|r| <Self as ::djogi::__private::pg::FromPgRow>::from_pg_row(r))
                            .collect::<::std::result::Result<::std::vec::Vec<Self>, _>>()?;
                        #emit_outbox_bulk_save
                        ::std::result::Result::Ok(created)
            };
            let insecure_bulk_upsert_scoped =
                event_scoped(model_attrs.events, insecure_bulk_upsert_statements);

            quote! {
                /// Bulk-upsert rows.
                /// Identical to [`bulk_upsert`], including its `Save` event per returned
                /// row on a `#[model(events)]` model.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn bulk_upsert_insecurely<'ctx>(
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                    rows: ::std::vec::Vec<Self>,
                    conflict_cols: &'ctx [&'static str],
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<::std::vec::Vec<Self>, ::djogi::DjogiError>,
                > + ::std::marker::Send + 'ctx {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "bulk_upsert_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #bulk_upsert_insecurely_guard
                        // Validate the conflict target before row security
                        // is lifted or any row is considered.
                        ::djogi::__private::query::__bulk_upsert_preflight::<Self>(
                            "bulk_upsert_insecurely",
                            conflict_cols,
                        )?;
                        ::djogi::__bypass::RawAccessExt::raw_execute(ctx, "SET LOCAL row_security = off", &[]).await?;
                        if rows.is_empty() {
                            return ::std::result::Result::Ok(::std::vec::Vec::new());
                        }
                        #insecure_bulk_upsert_scoped
                    }
                }
            }
        };

        quote! {
            impl #impl_generics #name #ty_generics #where_clause {
                /// Fetch a single row by primary key without a tenant predicate in the SQL.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn get_insecurely<'ctx>(
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                    id: <Self as ::djogi::model::Model>::Pk,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<Self, ::djogi::DjogiError>,
                > + ::std::marker::Send + 'ctx {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "get_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        ::djogi::__bypass::RawAccessExt::raw_execute(ctx, "SET LOCAL row_security = off", &[]).await?;
                        <Self as ::djogi::model::Model>::get(ctx, id).await
                    }
                }

                /// Insert a new row.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn create_insecurely<'ctx>(
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                    value: Self,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<Self, ::djogi::DjogiError>,
                > + ::std::marker::Send + 'ctx {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "create_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #create_insecurely_guard
                        ::djogi::__bypass::RawAccessExt::raw_execute(ctx, "SET LOCAL row_security = off", &[]).await?;
                        <Self as ::djogi::model::Model>::create(ctx, value).await
                    }
                }

                /// Save (UPDATE) this row.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn save_insecurely<'ctx>(
                    &'ctx mut self,
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<(), ::djogi::DjogiError>,
                > + ::std::marker::Send + 'ctx {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "save_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #save_insecurely_guard
                        ::djogi::__bypass::RawAccessExt::raw_execute(ctx, "SET LOCAL row_security = off", &[]).await?;
                        <Self as ::djogi::model::Model>::save(self, ctx).await
                    }
                }

                /// Delete this row.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn delete_insecurely<'ctx>(
                    self,
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<(), ::djogi::DjogiError>,
                > + ::std::marker::Send + 'ctx {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "delete_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #delete_insecurely_guard
                        ::djogi::__bypass::RawAccessExt::raw_execute(ctx, "SET LOCAL row_security = off", &[]).await?;
                        <Self as ::djogi::model::Model>::delete(self, ctx).await
                    }
                }

                /// Delete this row and return the pre-delete snapshot.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn delete_returning_insecurely<'ctx>(
                    self,
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<Self, ::djogi::DjogiError>,
                > + ::std::marker::Send + 'ctx {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "delete_returning_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #delete_returning_insecurely_guard
                        ::djogi::__bypass::RawAccessExt::raw_execute(
                            ctx,
                            "SET LOCAL row_security = off",
                            &[],
                        )
                        .await?;
                        <Self as ::djogi::model::Model>::delete_returning(self, ctx).await
                    }
                }

                /// Update this row and return old/new snapshots.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn update_returning_pair_insecurely<'ctx>(
                    self,
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<
                        ::djogi::query::ReturningPair<Self>,
                        ::djogi::DjogiError,
                    >,
                > + ::std::marker::Send + 'ctx {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "update_returning_pair_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #update_returning_pair_insecurely_guard
                        ::djogi::__bypass::RawAccessExt::raw_execute(
                            ctx,
                            "SET LOCAL row_security = off",
                            &[],
                        )
                        .await?;
                        <Self as ::djogi::model::Model>::update_returning_pair(self, ctx).await
                    }
                }

                /// Return a lazy `QuerySet<Self>` without any tenant predicate.
                /// This method is synchronous and issues no SQL until a terminal method
                /// (`.fetch_all`, `.fetch_one`, etc.) is called. It does not bypass
                /// row-level security: a role subject to a policy still sees only what the
                /// policy allows.
                /// It emits a `tracing::warn!` with `model`, `method` and `caller` fields
                /// when the queryset is constructed; call sites are grep-able via `_insecurely`.
                #[track_caller]
                pub fn objects_insecurely() -> ::djogi::query::QuerySet<Self> {
                    ::djogi::__private::tracing::warn!(
                        model = #model_name_str,
                        method = "objects_insecurely",
                        caller = %::std::panic::Location::caller(),
                        "insecure method bypasses tenant scope",
                    );
                    <Self as ::djogi::model::Model>::objects()
                }

                /// Bulk-update rows by primary key without a tenant predicate in the SQL.
                /// Issues `SET LOCAL row_security = off` before the statement. That
                /// setting **does not bypass** row-level security: for a role subject to a
                /// policy the statement fails, and only a role that already bypasses RLS
                /// reaches every row. It applies only inside
                /// [`atomic()`](::djogi::transaction::atomic).
                /// Every call emits a `tracing::warn!` with `model`, `method` and `caller`
                /// fields; call sites are grep-able via `_insecurely`.
                /// # Type-parameter bounds
                /// The `F: Send + 'ctx` bound is tighter than [`bulk_update`]'s
                /// because the sync-wrapper + `#[track_caller]` pattern requires
                /// `impl Future + Send + 'ctx` as the return type, which in turn
                /// requires every value captured into the future to satisfy it.
                /// `A` is only the return type of `F` — it never lives inside the
                /// future — so it keeps its unbounded shape.
                /// `bulk_update`'s `async fn` surface infers bounds implicitly — we
                /// cannot use `async fn` here because `#[track_caller]` would not
                /// reflect the user's call site.
                #[track_caller]
                pub fn bulk_update_insecurely<'ctx, F, A>(
                    ctx: &'ctx mut ::djogi::context::DjogiContext,
                    ids: ::std::vec::Vec<<Self as ::djogi::model::Model>::Pk>,
                    closure: F,
                ) -> impl ::std::future::Future<
                    Output = ::std::result::Result<u64, ::djogi::DjogiError>,
                > + ::std::marker::Send + 'ctx
                where
                    F: ::std::ops::FnOnce(<Self as ::djogi::model::Model>::Fields) -> A
                        + ::std::marker::Send + 'ctx,
                    A: ::djogi::query::IntoAssignments<Self>,
                {
                    let __caller = ::std::panic::Location::caller();
                    async move {
                        ::djogi::__private::tracing::warn!(
                            model = #model_name_str,
                            method = "bulk_update_insecurely",
                            caller = %__caller,
                            "insecure method bypasses tenant scope",
                        );
                        #bulk_update_insecurely_guard
                        // Validate the statement before row security is
                        // lifted or the empty-input return.
                        let __empty = ids.is_empty();
                        let __stmt = <Self as ::djogi::model::Model>::objects()
                            .filter(|f| f.id().in_(ids))
                            .update(closure);
                        __stmt.__validate("bulk_update_insecurely")?;
                        ::djogi::__bypass::RawAccessExt::raw_execute(ctx, "SET LOCAL row_security = off", &[]).await?;
                        if __empty { return ::std::result::Result::Ok(0); }
                        __stmt.execute(ctx).await
                    }
                }

                #bulk_create_insecurely_body

                #bulk_upsert_insecurely_body
            }
        }
    } else {
        quote! {}
    };

    // -------------------------------------------------------------------------
    // `objects_including_deleted` — soft-delete bypass inherent method.
    // Emitted ONLY when `#[model(soft_deletable)]` is declared. For every
    // other model this block is empty — no inherent methods, no associated
    // items, no compile-time surface at all.
    //
    // ## Design
    // The method constructs a `QuerySet<Self>` that includes soft-deleted rows
    // (rows where `deleted_at IS NOT NULL`) while preserving any proxy-scope
    // default filter that may be active on this model. It does NOT bypass
    // proxy filters — only the soft-delete IS NULL leaf is dropped.
    //
    // This is achieved by calling `QuerySet::__new_with_explicit_condition`,
    // passing the result of `Model::__soft_delete_inclusive_condition` (the
    // proxy-only condition, or `None` for plain soft-deletable models). The
    // `__new_with_explicit_condition` constructor is `#[doc(hidden)] pub` so
    // it is callable from adopter crates where the macro emission runs; a
    // `pub(crate)` ctor would fail E0624 there.
    //
    // ## Path routing
    // `QuerySet`, `QuerySet::__new_with_explicit_condition`, and
    // `Model::__soft_delete_inclusive_condition` are all routed through
    // their public re-export paths so this emission compiles in
    // adopter crates without any extra deps beyond `djogi`.
    // -------------------------------------------------------------------------
    let soft_deletable_bypass_impl = if model_attrs.soft_deletable {
        quote! {
            impl #impl_generics #name #ty_generics #where_clause {
                /// Returns a lazy `QuerySet` that includes **all** rows —
                /// including those where `deleted_at` is non-`NULL` — while
                /// still honouring any proxy scope that is active on this model.
                ///
                /// The default [`Model::objects()`] on a soft-deletable model
                /// applies a `deleted_at IS NULL` filter automatically; this
                /// method drops that filter so callers can inspect or restore
                /// deleted records. It is the intended entry point for
                /// administrative and audit use cases.
                ///
                /// # Proxy + soft-deletable composition
                /// When the model is ALSO a proxy (`#[model(proxy_for = …)]`),
                /// the proxy's own `default_filter` is still applied. Only the
                /// soft-delete IS NULL leaf is bypassed. This preserves the
                /// proxy's tenant scoping.
                ///
                /// # Auditing
                /// Every call site is grep-able via `objects_including_deleted`,
                /// and a `tracing::warn!` carrying `model`, `method`, and
                /// `caller` fields is emitted synchronously when the queryset is
                /// constructed — mirroring the tenant `objects_insecurely()`
                /// audit trail so a bypass leaves both a static (grep) and a
                /// runtime (log) signal.
                ///
                /// This method itself is synchronous — it constructs the queryset
                /// only; no SQL is issued until a terminal method
                /// (`.fetch_all`, `.fetch_one`, etc.) is called.
                #[track_caller]
                #[must_use = "querysets are lazy — dropping one silently omits the query"]
                pub fn objects_including_deleted() -> ::djogi::query::QuerySet<Self> {
                    ::djogi::__private::tracing::warn!(
                        model = #model_name_str,
                        method = "objects_including_deleted",
                        caller = %::std::panic::Location::caller(),
                        "soft-delete default filter bypassed — query includes deleted rows",
                    );
                    ::djogi::query::QuerySet::<Self>::__new_with_explicit_condition(
                        <Self as ::djogi::model::Model>::__soft_delete_inclusive_condition(),
                    )
                }
            }
        }
    } else {
        quote! {}
    };

    // -------------------------------------------------------------------------
    // Assemble the full impl block.
    // -------------------------------------------------------------------------
    quote! {
        #sequence_compile_err
        #create_with_id_impl
        #bulk_methods_impl
        #insecurely_impl
        #soft_deletable_bypass_impl

        // Satisfy the `Model: __sealed::Sealed` supertrait. The marker is
        // `#[doc(hidden)] pub` so this expansion can name it, which keeps
        // an accidental hand-rolled `impl Model for T` from compiling; a
        // deliberate one that also implements the marker is outside the
        // supported surface. Djogi trusts the `table_name()` and
        // `descriptor().fields[].name` strings a model supplies (its
        // identifier validators check spelling, not provenance), and the
        // macro is the supported emitter of both impls.
        impl #impl_generics ::djogi::model::__sealed::Sealed for #name #ty_generics #where_clause {}

        impl #impl_generics ::djogi::model::Model for #name #ty_generics #where_clause {
            type Pk = #pk_type_tokens;

            // Typed field handles — the ZST generated alongside this impl by
            // `stubs::expand` / `fields::expand`.
            // Its `Default` impl lets `QuerySet::filter` construct the handle
            // inside the closure without the caller naming the type.
            type Fields = #fields_name;

            fn table_name() -> &'static str {
                #table
            }

            fn pk_value(&self) -> &Self::Pk {
                #pk_value_body
            }

            #descriptor_impl

            #proxy_default_filter_override
            #proxy_default_order_override
            #soft_delete_inclusive_condition_override

            fn get(
                ctx: &mut ::djogi::context::DjogiContext,
                id: Self::Pk,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<Self, ::djogi::DjogiError>,
            > + ::std::marker::Send {
                #get_body
            }

            fn create(
                ctx: &mut ::djogi::context::DjogiContext,
                value: Self,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<Self, ::djogi::DjogiError>,
            > + ::std::marker::Send {
                #create_body
            }

            fn save<'ctx>(
                &'ctx mut self,
                ctx: &'ctx mut ::djogi::context::DjogiContext,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<(), ::djogi::DjogiError>,
            > + ::std::marker::Send + 'ctx {
                // RPITIT captures `&self`'s lifetime into the returned future's
                // hidden lifetime, so the async block can borrow `&self.#f`
                // across `.await` without cloning. `Model: Send + Sync` makes
                // `&Self: Send` so the returned future satisfies `+ Send`.
                #save_body
            }

            fn delete(
                #delete_self_pat,
                ctx: &mut ::djogi::context::DjogiContext,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<(), ::djogi::DjogiError>,
            > + ::std::marker::Send {
                #delete_body
            }

            fn refresh_from_db<'ctx>(
                &'ctx self,
                ctx: &'ctx mut ::djogi::context::DjogiContext,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<Self, ::djogi::DjogiError>,
            > + ::std::marker::Send + 'ctx {
                #refresh_body
            }

            // PG18 OLD/NEW RETURNING.
            fn update_returning_pair(
                mut self,
                ctx: &mut ::djogi::context::DjogiContext,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<
                    ::djogi::query::ReturningPair<Self>,
                    ::djogi::DjogiError,
                >,
            > + ::std::marker::Send {
                // `mut self` lets before_save take `&mut self` even though
                // the consuming path has already moved `self` in. Rust
                // permits `mut self` as a binding pattern in `fn` signatures.
                #update_returning_pair_body
            }

            fn delete_returning(
                #drp_self_pat,
                ctx: &mut ::djogi::context::DjogiContext,
            ) -> impl ::std::future::Future<
                Output = ::std::result::Result<Self, ::djogi::DjogiError>,
            > + ::std::marker::Send {
                #delete_returning_body
            }

            // Bulk RETURNING save outbox hook.
            // Non-events models inherit `Model` default no-op.
            #emit_outbox_returning_save_override
            // Shared save-style on_commit cache invalidation hook.
            #emit_on_save_cache_invalidation_override
            // Bulk save-style on_commit cache invalidation hook.
            #emit_bulk_on_save_cache_invalidation_override

            // 6 — soft-deletable tombstone signal.
            // Emitted only for `#[model(soft_deletable)]` models; non-soft-deletable
            // models inherit the `Model` trait's default `false` impl.
            #delta_should_tombstone_override

            // Portable-field SQL emission override.
            // Replaces the default `Model::__djogi_emit_field_predicate`
            // hook (which returns `UnsupportedModel`) with a generated
            // `(field_name, LookupOp)` dispatch keyed off the shared
            // portable field metadata. Hand-written `Model` impls (test
            // fixtures, internal stubs) keep the trait default and
            // surface a typed error if a portable predicate against
            // them ever reaches SQL emission.
            #emit_field_predicate_override
        }
    }
}

// ── `Model::__djogi_emit_field_predicate` emission ──────────────────────
// The helper is split out of `expand` so `expand`'s body stays focused on
// CRUD emission. Inputs are the model's struct ident + the shared
// portable-field metadata vector built by
// `super::portable_field_emit::build`.

/// Build the `Model::__djogi_emit_field_predicate` override block.
/// Returns an empty token stream when `portable_field_info` is empty
/// (e.g., `pk = None` models — the early return in [`expand`] handles
/// those, but the helper stays defensive in case the caller threads
/// an empty slice for any reason). The empty-vec branch falls through
/// to the trait's default impl in `crate::model`, which returns
/// `PortablePredicateError::UnsupportedModel`.
/// The emitted match has one or more arms per known portable field
/// (Eq / Neq / Gt / Gte / Lt / Lte / Between / In / NotIn / IsNull /
/// IsNotNull / pattern family, depending on `field_kind`), one
/// catch-all arm per known field for non-portable operators, then a
/// single final unknown-field arm. Every helper call goes through
/// `::djogi::__private::query::portable_emit::*` so the macro emission
/// compiles in adopter crates without an explicit dep on
/// `crate::query::portable::emit`.
fn emit_djogi_emit_field_predicate(
    model_name: &syn::Ident,
    portable_field_info: &[PortableFieldEmitInfo],
) -> TokenStream {
    if portable_field_info.is_empty() {
        // Defensive: the trait default handles this case, so the
        // override emit is purely additive and we can skip it
        // entirely when there's nothing to dispatch on.
        return TokenStream::new();
    }

    let mut arms: Vec<TokenStream> = Vec::with_capacity(portable_field_info.len() * 6);

    for info in portable_field_info {
        let column = info.column_name.as_str();
        match info.field_kind {
            PortableFieldKind::Scalar => {
                let ty = &info.rust_type;
                arms.extend(scalar_arms(model_name, ty, column, /*ordering=*/ true));
                // Final per-field wildcard for unknown operators.
                arms.push(quote! {
                    (#column, op) => ::std::result::Result::Err(
                        ::djogi::__private::query::PortablePredicateError::UnsupportedLookup {
                            field: #column,
                            op,
                        },
                    ),
                });
            }
            PortableFieldKind::Bool => {
                let ty = &info.rust_type;
                // bool has no ordering / pattern surface; only equality
                // and list arms make sense.
                arms.extend(scalar_arms(
                    model_name, ty, column, /*ordering=*/ false,
                ));
                arms.push(quote! {
                    (#column, op) => ::std::result::Result::Err(
                        ::djogi::__private::query::PortablePredicateError::UnsupportedLookup {
                            field: #column,
                            op,
                        },
                    ),
                });
            }
            PortableFieldKind::String => {
                let ty = &info.rust_type;
                arms.extend(scalar_arms(
                    model_name, ty, column, /*ordering=*/ false,
                ));
                arms.extend(string_pattern_arms(model_name, column));
                arms.push(quote! {
                    (#column, op) => ::std::result::Result::Err(
                        ::djogi::__private::query::PortablePredicateError::UnsupportedLookup {
                            field: #column,
                            op,
                        },
                    ),
                });
            }
            PortableFieldKind::OptionScalar
            | PortableFieldKind::OptionBool
            | PortableFieldKind::OptionString
            | PortableFieldKind::OptionArray
            | PortableFieldKind::OptionRelationOrVisage => {
                // `option_inner_type` MUST be Some for portable Option*
                // kinds — `classify` populates it for OptionScalar /
                // OptionString / OptionBool / OptionRelationOrVisage. Defensive `expect` so a
                // future bug in `portable_field_emit::classify` fails
                // loudly during macro expansion rather than emitting
                // wrong arms.
                let inner = info
                    .option_inner_type
                    .as_ref()
                    .expect("Option* portable kind must carry an inner type");
                let supports_ordering = matches!(info.field_kind, PortableFieldKind::OptionScalar);
                arms.extend(option_arms(
                    model_name,
                    inner,
                    column,
                    supports_ordering,
                    info.tracked_wrapped,
                ));
                arms.push(quote! {
                    (#column, op) => ::std::result::Result::Err(
                        ::djogi::__private::query::PortablePredicateError::UnsupportedLookup {
                            field: #column,
                            op,
                        },
                    ),
                });
            }
            PortableFieldKind::RelationOrVisage => {
                let ty = &info.rust_type;
                // Root FK/O2O wrapper columns support equality and
                // membership because their cached value is the same key
                // wrapper SQL binds through. Traversal remains on the
                // SQL-only field view, and ordering/pattern operators are
                // intentionally unsupported.
                arms.extend(scalar_arms(
                    model_name, ty, column, /*ordering=*/ false,
                ));
                arms.push(quote! {
                    (#column, op) => ::std::result::Result::Err(
                        ::djogi::__private::query::PortablePredicateError::UnsupportedLookup {
                            field: #column,
                            op,
                        },
                    ),
                });
            }
            PortableFieldKind::Array => {
                let ty = &info.rust_type;
                // One-dimensional Postgres arrays support equality and list
                // membership with the same length/order/element semantics as
                // Rust `Vec<T>` equality. Array-specific operators remain
                // SQL-only on the explicit-PG surface.
                arms.extend(scalar_arms(
                    model_name, ty, column, /*ordering=*/ false,
                ));
                arms.push(quote! {
                    (#column, op) => ::std::result::Result::Err(
                        ::djogi::__private::query::PortablePredicateError::UnsupportedLookup {
                            field: #column,
                            op,
                        },
                    ),
                });
            }
            PortableFieldKind::Jsonb
            | PortableFieldKind::Spatial
            | PortableFieldKind::FtsComputed
            | PortableFieldKind::Unsupported => {
                let ty = &info.rust_type;
                // Non-portable kinds get a single catch-all arm
                // returning the typed `UnsupportedFieldType` error,
                // except for runtime-registered DjogiEnum codecs. The
                // model macro cannot observe sibling derives, so
                // DjogiEnum fields still classify as `Unsupported`
                // here and opt into SQL lowering through the registry
                // emitted by `#[derive(DjogiEnum)]`.
                // `LookupOp` is `#[non_exhaustive]`; this single arm
                // covers every current and future variant for the
                // field.
                arms.push(quote! {
                    (#column, _) => ::djogi::__private::query::portable_emit::emit_registered_custom::<#model_name, #ty>(
                        acc, ctx, #column, field,
                    ),
                });
            }
        }
    }

    // Final unknown-field arm — any (field_name, _) pair that did not
    // match a known field above. Returns `UnsupportedField` with the
    // observed `field_name`. This handles future field additions (a
    // user adds a new column but somehow constructs a portable
    // predicate against it before recompiling) and macros that
    // forward through the override (visage paths, dynamic fixtures)
    // without an exact match.
    arms.push(quote! {
        (field_name, _) => ::std::result::Result::Err(
            ::djogi::__private::query::PortablePredicateError::UnsupportedField {
                field: field_name,
            },
        ),
    });

    quote! {
        #[doc(hidden)]
        fn __djogi_emit_field_predicate(
            acc: &mut ::djogi::__private::pg::SqlAccumulator,
            field: &::djogi::types::FieldPredicate<Self>,
            ctx: ::djogi::__private::query::SqlEmitContext,
        ) -> ::std::result::Result<
            (),
            ::djogi::__private::query::PortablePredicateError,
        > {
            match (field.field_name(), field.op()) {
                #(#arms)*
            }
        }
    }
}

/// Emit the equality / list arms for a portable scalar-shaped field
/// (used by `Scalar`, `Bool`, `String`, and as the inner-payload
/// fallback for `Option*` kinds via [`option_arms`]).
/// `ordering = true` adds `Gt` / `Gte` / `Lt` / `Lte` / `Between`
/// arms; `false` skips them (used for `Bool` and `String` whose
/// portable surfaces don't expose ordering — `String` only gets
/// ordering through `explicit_pg_predicate()` because Postgres text
/// collation differs from Rust byte ordering, and `bool` has no
/// natural ordering at all).
fn scalar_arms(
    model_name: &syn::Ident,
    ty: &syn::Type,
    column: &str,
    ordering: bool,
) -> Vec<TokenStream> {
    let mut out = vec![
        quote! {
            (#column, ::djogi::types::LookupOp::Eq) =>
                ::djogi::__private::query::portable_emit::emit_value::<#model_name, #ty>(
                    acc, ctx, #column, " = ", field,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::Neq) =>
                ::djogi::__private::query::portable_emit::emit_value::<#model_name, #ty>(
                    acc, ctx, #column, " <> ", field,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::In) =>
                ::djogi::__private::query::portable_emit::emit_list::<#model_name, #ty>(
                    acc, ctx, #column, field, false,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::NotIn) =>
                ::djogi::__private::query::portable_emit::emit_list::<#model_name, #ty>(
                    acc, ctx, #column, field, true,
                ),
        },
    ];

    if ordering {
        out.extend([
            quote! {
                (#column, ::djogi::types::LookupOp::Gt) =>
                    ::djogi::__private::query::portable_emit::emit_value::<#model_name, #ty>(
                        acc, ctx, #column, " > ", field,
                    ),
            },
            quote! {
                (#column, ::djogi::types::LookupOp::Gte) =>
                    ::djogi::__private::query::portable_emit::emit_value::<#model_name, #ty>(
                        acc, ctx, #column, " >= ", field,
                    ),
            },
            quote! {
                (#column, ::djogi::types::LookupOp::Lt) =>
                    ::djogi::__private::query::portable_emit::emit_value::<#model_name, #ty>(
                        acc, ctx, #column, " < ", field,
                    ),
            },
            quote! {
                (#column, ::djogi::types::LookupOp::Lte) =>
                    ::djogi::__private::query::portable_emit::emit_value::<#model_name, #ty>(
                        acc, ctx, #column, " <= ", field,
                    ),
            },
            quote! {
                (#column, ::djogi::types::LookupOp::Between) =>
                    ::djogi::__private::query::portable_emit::emit_pair::<#model_name, #ty>(
                        acc, ctx, #column, field,
                    ),
            },
        ]);
    }
    out
}

/// Emit the LIKE/ILIKE family arms for a non-Option `String` field.
/// Sassi's `Field<T, String>` exposes the case-sensitive `Contains` /
/// `StartsWith` / `EndsWith` ops AND the ASCII-stable case-insensitive
/// `IContains` / `IStartsWith` / `IEndsWith` / `IExact` ops. Each
/// arm dispatches to the hidden
/// `portable_emit::emit_string_pattern` helper with the matching
/// `PatternOp` variant; the helper escapes user-supplied `%` / `_` /
/// `\\` and wraps the pattern with the substring / prefix / suffix
/// shape per op. `IExact` emits a no-wildcard `COLLATE "C" ILIKE`
/// comparison so exact user input cannot become a wildcard match.
fn string_pattern_arms(_model_name: &syn::Ident, column: &str) -> Vec<TokenStream> {
    vec![
        quote! {
            (#column, ::djogi::types::LookupOp::Contains) =>
                ::djogi::__private::query::portable_emit::emit_string_pattern(
                    acc, ctx, #column,
                    ::djogi::__private::query::portable_emit::PatternOp::Contains,
                    field,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::IContains) =>
                ::djogi::__private::query::portable_emit::emit_string_pattern(
                    acc, ctx, #column,
                    ::djogi::__private::query::portable_emit::PatternOp::IContains,
                    field,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::StartsWith) =>
                ::djogi::__private::query::portable_emit::emit_string_pattern(
                    acc, ctx, #column,
                    ::djogi::__private::query::portable_emit::PatternOp::StartsWith,
                    field,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::IStartsWith) =>
                ::djogi::__private::query::portable_emit::emit_string_pattern(
                    acc, ctx, #column,
                    ::djogi::__private::query::portable_emit::PatternOp::IStartsWith,
                    field,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::EndsWith) =>
                ::djogi::__private::query::portable_emit::emit_string_pattern(
                    acc, ctx, #column,
                    ::djogi::__private::query::portable_emit::PatternOp::EndsWith,
                    field,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::IEndsWith) =>
                ::djogi::__private::query::portable_emit::emit_string_pattern(
                    acc, ctx, #column,
                    ::djogi::__private::query::portable_emit::PatternOp::IEndsWith,
                    field,
                ),
        },
        quote! {
            (#column, ::djogi::types::LookupOp::IExact) =>
                ::djogi::__private::query::portable_emit::emit_string_pattern(
                    acc, ctx, #column,
                    ::djogi::__private::query::portable_emit::PatternOp::IExact,
                    field,
                ),
        },
    ]
}

/// Emit arms for a portable `Option<U>` field.
/// Each arm tries the `Option<U>` payload shape first (matching
/// `DjogiField::eq(Some|None)` / direct `.in_([Some, None])` calls),
/// then falls back to the inner `U` (matching `.some().eq(_)` /
/// `.some().in_([_])` calls via `DjogiPresentField`). If neither shape
/// matches, the arm returns `ValueTypeMismatch` rather than panicking.
/// `IsNull` / `IsNotNull` arms use the helper-side `emit_null` shape
/// directly because Sassi carries an inert `Arc<()>` payload for them
/// and `emit_null` does not consume `field`.
/// Direct `Option<U>` ordering returns `UnsupportedLookup` because
/// Rust's `Option` ordering (`None < Some(_)`) does not match SQL
/// three-valued NULL semantics. Inner-`U` ordering (`PresentField`
/// payloads) is supported when `supports_ordering = true` (i.e. the
/// kind is `OptionScalar`).
/// # Tracked-wrapped fields
/// `tracked_wrapped = true` indicates the original Rust column type was
/// `Tracked<Option<U>>` (or `Tracked<Option<String>>` /
/// `Tracked<Option<bool>>`). The `IntoPortableFieldValue<Tracked<V>> for V`
/// blanket on the field-side surface wraps caller arguments into
/// `Tracked::new(_)` before storing them in the type-erased
/// `FieldPredicate::value` payload, so the predicate value reaching
/// this dispatch is `Tracked<Option<U>>` rather than the bare
/// `Option<U>` the original arm chain expected. We prepend a
/// Tracked-aware fallback that downcasts to `Tracked<Option<U>>`
/// (or `Tracked<U>` for the `.some()`-style payload, which today is
/// unreachable from the public API but kept symmetric for future
/// surface additions) and forwards through the same `emit_option_*`
/// helpers using `Deref::deref` to project the inner reference.
/// Without this fallback every `f.tracked_optional().eq(Some(v))` /
/// `.neq(_)` / `.in_([_])` / `.not_in([_])` call against a
/// `Tracked<Option<U>>` column lands on `ValueTypeMismatch` at runtime.
fn option_arms(
    model_name: &syn::Ident,
    inner: &syn::Type,
    column: &str,
    supports_ordering: bool,
    tracked_wrapped: bool,
) -> Vec<TokenStream> {
    let mut out = Vec::with_capacity(16);

    // Pre-built Tracked-aware fallback fragments. Each yields zero-or-more
    // `if let Some(value) = value_as::<Tracked<…>>(field) { return …; }`
    // statements that run before the bare-`Option<U>` / `U` chain. Empty
    // when the field is not Tracked-wrapped — the existing chain stays
    // identical to the non-Tracked emission so call sites do not pay any
    // extra type-tag downcast for plain `Option<U>` columns.
    let tracked_eq_prelude = if tracked_wrapped {
        quote! {
            if let ::std::option::Option::Some(value) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::djogi::Tracked<::std::option::Option<#inner>>,
                >(field)
            {
                return ::djogi::__private::query::portable_emit::emit_option_eq::<#inner>(
                    acc, ctx, #column, ::std::ops::Deref::deref(value),
                );
            }
            if let ::std::option::Option::Some(value) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::djogi::Tracked<#inner>,
                >(field)
            {
                return ::djogi::__private::query::portable_emit::emit_value_ref::<#inner>(
                    acc, ctx, #column, " = ", ::std::ops::Deref::deref(value),
                );
            }
        }
    } else {
        TokenStream::new()
    };
    let tracked_neq_prelude = if tracked_wrapped {
        quote! {
            if let ::std::option::Option::Some(value) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::djogi::Tracked<::std::option::Option<#inner>>,
                >(field)
            {
                return ::djogi::__private::query::portable_emit::emit_option_neq::<#inner>(
                    acc, ctx, #column, ::std::ops::Deref::deref(value),
                );
            }
            if let ::std::option::Option::Some(value) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::djogi::Tracked<#inner>,
                >(field)
            {
                return ::djogi::__private::query::portable_emit::emit_value_ref::<#inner>(
                    acc, ctx, #column, " <> ", ::std::ops::Deref::deref(value),
                );
            }
        }
    } else {
        TokenStream::new()
    };
    // For `in_` / `not_in` the wrapped shape is
    // `Vec<Tracked<Option<U>>>` (not `Tracked<Vec<Option<U>>>`):
    // `IntoPortableFieldValue` runs per-element on the user's
    // `Vec<Option<U>>` argument, wrapping each `Option<U>` into a
    // `Tracked<Option<U>>` before sassi collects them. The fallback
    // therefore downcasts the stored payload as `Vec<Tracked<Option<U>>>`,
    // projects each entry through `Deref` into a fresh `Vec<Option<U>>`
    // (Option<U> is `Clone` whenever U is — required by the bind path
    // already), then forwards to the existing scalar-shape helpers so
    // the SQL emission stays identical to the non-Tracked path.
    let tracked_in_prelude = if tracked_wrapped {
        quote! {
            if let ::std::option::Option::Some(values) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::vec::Vec<::djogi::Tracked<::std::option::Option<#inner>>>,
                >(field)
            {
                let projected: ::std::vec::Vec<::std::option::Option<#inner>> = values
                    .iter()
                    .map(|tracked| <
                        ::std::option::Option<#inner> as ::std::clone::Clone
                    >::clone(::std::ops::Deref::deref(tracked)))
                    .collect();
                return ::djogi::__private::query::portable_emit::emit_option_in::<#inner>(
                    acc, ctx, #column, &projected, false,
                );
            }
            if let ::std::option::Option::Some(values) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::vec::Vec<::djogi::Tracked<#inner>>,
                >(field)
            {
                let projected: ::std::vec::Vec<#inner> = values
                    .iter()
                    .map(|tracked| <#inner as ::std::clone::Clone>::clone(
                        ::std::ops::Deref::deref(tracked),
                    ))
                    .collect();
                return ::djogi::__private::query::portable_emit::emit_present_list::<#inner>(
                    acc, ctx, #column, &projected, false,
                );
            }
        }
    } else {
        TokenStream::new()
    };
    let tracked_not_in_prelude = if tracked_wrapped {
        quote! {
            if let ::std::option::Option::Some(values) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::vec::Vec<::djogi::Tracked<::std::option::Option<#inner>>>,
                >(field)
            {
                let projected: ::std::vec::Vec<::std::option::Option<#inner>> = values
                    .iter()
                    .map(|tracked| <
                        ::std::option::Option<#inner> as ::std::clone::Clone
                    >::clone(::std::ops::Deref::deref(tracked)))
                    .collect();
                return ::djogi::__private::query::portable_emit::emit_option_in::<#inner>(
                    acc, ctx, #column, &projected, true,
                );
            }
            if let ::std::option::Option::Some(values) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::vec::Vec<::djogi::Tracked<#inner>>,
                >(field)
            {
                let projected: ::std::vec::Vec<#inner> = values
                    .iter()
                    .map(|tracked| <#inner as ::std::clone::Clone>::clone(
                        ::std::ops::Deref::deref(tracked),
                    ))
                    .collect();
                return ::djogi::__private::query::portable_emit::emit_present_list::<#inner>(
                    acc, ctx, #column, &projected, true,
                );
            }
        }
    } else {
        TokenStream::new()
    };

    // Eq — Tracked<Option<U>> / Tracked<U> first (when Tracked-wrapped),
    // then direct Option<U>, then inner U via `.some()`.
    out.push(quote! {
        (#column, ::djogi::types::LookupOp::Eq) => {
            #tracked_eq_prelude
            if let ::std::option::Option::Some(value) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::option::Option<#inner>,
                >(field)
            {
                ::djogi::__private::query::portable_emit::emit_option_eq::<#inner>(
                    acc, ctx, #column, value,
                )
            } else if let ::std::option::Option::Some(value) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<#inner>(field)
            {
                ::djogi::__private::query::portable_emit::emit_value_ref::<#inner>(
                    acc, ctx, #column, " = ", value,
                )
            } else {
                ::std::result::Result::Err(
                    ::djogi::__private::query::PortablePredicateError::ValueTypeMismatch {
                        field: #column,
                        op: field.op(),
                    },
                )
            }
        },
    });

    // Neq — Tracked-aware fallback, then direct Option<U>, then inner U.
    out.push(quote! {
        (#column, ::djogi::types::LookupOp::Neq) => {
            #tracked_neq_prelude
            if let ::std::option::Option::Some(value) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::option::Option<#inner>,
                >(field)
            {
                ::djogi::__private::query::portable_emit::emit_option_neq::<#inner>(
                    acc, ctx, #column, value,
                )
            } else if let ::std::option::Option::Some(value) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<#inner>(field)
            {
                ::djogi::__private::query::portable_emit::emit_value_ref::<#inner>(
                    acc, ctx, #column, " <> ", value,
                )
            } else {
                ::std::result::Result::Err(
                    ::djogi::__private::query::PortablePredicateError::ValueTypeMismatch {
                        field: #column,
                        op: field.op(),
                    },
                )
            }
        },
    });

    // In — Tracked-aware fallback, then direct Vec<Option<U>>, then inner Vec<U>.
    out.push(quote! {
        (#column, ::djogi::types::LookupOp::In) => {
            #tracked_in_prelude
            if let ::std::option::Option::Some(values) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::vec::Vec<::std::option::Option<#inner>>,
                >(field)
            {
                ::djogi::__private::query::portable_emit::emit_option_in::<#inner>(
                    acc, ctx, #column, values, false,
                )
            } else if let ::std::option::Option::Some(values) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::vec::Vec<#inner>,
                >(field)
            {
                ::djogi::__private::query::portable_emit::emit_present_list::<#inner>(
                    acc, ctx, #column, values, false,
                )
            } else {
                ::std::result::Result::Err(
                    ::djogi::__private::query::PortablePredicateError::ValueTypeMismatch {
                        field: #column,
                        op: field.op(),
                    },
                )
            }
        },
    });

    // NotIn — Tracked-aware fallback, then direct Vec<Option<U>>, then inner Vec<U>.
    out.push(quote! {
        (#column, ::djogi::types::LookupOp::NotIn) => {
            #tracked_not_in_prelude
            if let ::std::option::Option::Some(values) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::vec::Vec<::std::option::Option<#inner>>,
                >(field)
            {
                ::djogi::__private::query::portable_emit::emit_option_in::<#inner>(
                    acc, ctx, #column, values, true,
                )
            } else if let ::std::option::Option::Some(values) =
                <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                    ::std::vec::Vec<#inner>,
                >(field)
            {
                ::djogi::__private::query::portable_emit::emit_present_list::<#inner>(
                    acc, ctx, #column, values, true,
                )
            } else {
                ::std::result::Result::Err(
                    ::djogi::__private::query::PortablePredicateError::ValueTypeMismatch {
                        field: #column,
                        op: field.op(),
                    },
                )
            }
        },
    });

    // IsNull / IsNotNull — inert `()` payload.
    out.push(quote! {
        (#column, ::djogi::types::LookupOp::IsNull) =>
            ::djogi::__private::query::portable_emit::emit_null(acc, ctx, #column, true),
    });
    out.push(quote! {
        (#column, ::djogi::types::LookupOp::IsNotNull) =>
            ::djogi::__private::query::portable_emit::emit_null(acc, ctx, #column, false),
    });

    if supports_ordering {
        // Ordering arms — only meaningful for the inner `U` payload
        // (i.e. predicates built via `.some().gt(_)` / `.gte(_)` /
        // `.lt(_)` / `.lte(_)` / `.between(_, _)`). Direct
        // `Option<U>` ordering is rejected at the `DjogiField` level
        // (no method exposed) and surfaces here as
        // `UnsupportedLookup` if a caller somehow constructs it.
        // For Tracked-wrapped fields the same `.some()` surface is
        // unreachable today (`Tracked<Option<U>>` does not implement
        // the `DjogiField<M, Option<U>>::some` extension), but a
        // Tracked-aware preamble keeps the dispatch symmetric: a
        // future API addition that exposes `.some()` for Tracked
        // fields will route through the same arms without a second
        // macro change.
        // Tracked-aware ordering preludes capture the downcast result and
        // forward to `emit_value_ref::<Tracked<U>>` / inline the
        // `BETWEEN` emission for the pair shape. `Tracked<T>: ToSql`
        // forwards binds to the inner value, so the bound SQL bytes
        // match what a bare-`U` bind would produce — column comparison
        // stays exact across the Tracked wrapper.
        let tracked_ord_prelude = |op_token: &str| {
            if tracked_wrapped {
                quote! {
                    if let ::std::option::Option::Some(value) =
                        <::djogi::types::FieldPredicate<#model_name>>::value_as::<
                            ::djogi::Tracked<#inner>,
                        >(field)
                    {
                        return ::djogi::__private::query::portable_emit::emit_value_ref::<
                            ::djogi::Tracked<#inner>,
                        >(acc, ctx, #column, #op_token, value);
                    }
                }
            } else {
                TokenStream::new()
            }
        };
        let tracked_between_prelude = if tracked_wrapped {
            quote! {
                if <::djogi::types::FieldPredicate<#model_name>>::value_as::<(
                    ::djogi::Tracked<#inner>,
                    ::djogi::Tracked<#inner>,
                )>(field).is_some()
                {
                    return ::djogi::__private::query::portable_emit::emit_pair::<
                        #model_name, ::djogi::Tracked<#inner>,
                    >(acc, ctx, #column, field);
                }
            }
        } else {
            TokenStream::new()
        };
        let gt_prelude = tracked_ord_prelude(" > ");
        let gte_prelude = tracked_ord_prelude(" >= ");
        let lt_prelude = tracked_ord_prelude(" < ");
        let lte_prelude = tracked_ord_prelude(" <= ");
        out.extend([
            quote! {
                (#column, ::djogi::types::LookupOp::Gt) => {
                    #gt_prelude
                    ::djogi::__private::query::portable_emit::emit_value::<
                        #model_name, #inner,
                    >(acc, ctx, #column, " > ", field)
                },
            },
            quote! {
                (#column, ::djogi::types::LookupOp::Gte) => {
                    #gte_prelude
                    ::djogi::__private::query::portable_emit::emit_value::<
                        #model_name, #inner,
                    >(acc, ctx, #column, " >= ", field)
                },
            },
            quote! {
                (#column, ::djogi::types::LookupOp::Lt) => {
                    #lt_prelude
                    ::djogi::__private::query::portable_emit::emit_value::<
                        #model_name, #inner,
                    >(acc, ctx, #column, " < ", field)
                },
            },
            quote! {
                (#column, ::djogi::types::LookupOp::Lte) => {
                    #lte_prelude
                    ::djogi::__private::query::portable_emit::emit_value::<
                        #model_name, #inner,
                    >(acc, ctx, #column, " <= ", field)
                },
            },
            quote! {
                (#column, ::djogi::types::LookupOp::Between) => {
                    #tracked_between_prelude
                    ::djogi::__private::query::portable_emit::emit_pair::<
                        #model_name, #inner,
                    >(acc, ctx, #column, field)
                },
            },
        ]);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::{build_old_new_returning_suffix, old_new_returning_alias};
    use proc_macro2::TokenStream;
    use quote::{ToTokens, quote};

    /// Expand `#[model(#attr)] #item` through the full model pipeline and
    /// parse the output back into items.
    fn expand_model(attr: TokenStream, item: TokenStream) -> syn::File {
        let expanded = crate::model::expand(attr, item);
        syn::parse2(expanded).expect("model expansion parses as Rust items")
    }

    /// Whitespace-free text of a method body, located by method name across
    /// every `impl` block of the expansion.
    fn method_body(file: &syn::File, name: &str) -> String {
        let block = file
            .items
            .iter()
            .filter_map(|item| match item {
                syn::Item::Impl(item_impl) => Some(item_impl),
                _ => None,
            })
            .flat_map(|item_impl| item_impl.items.iter())
            .find_map(|impl_item| match impl_item {
                syn::ImplItem::Fn(f) if f.sig.ident == name => Some(&f.block),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expansion must define method `{name}`"));
        block
            .to_token_stream()
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// The codec call for `field`, authenticated under the model's storage
    /// owner rather than a literal struct name.
    fn encode_call(field: &str) -> String {
        format!(
            "<::djogi::__private::field_codec_aes::Aes256GcmV1as::djogi::field_codec::FieldCodec>::encode(<Selfas::djogi::__private::StorageModel>::STORAGE_OWNER,\"{field}\","
        )
    }

    fn encrypted_model() -> syn::File {
        expand_model(
            quote! { table = "secret_box_emit", pk = HeerId, idempotency_key = "request_key" },
            quote! {
                #[derive(Clone)]
                pub struct SecretBox {
                    pub request_key: String,
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted token",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub token: String,
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted recovery value",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub recovery: Option<String>,
                }
            },
        )
    }

    #[test]
    fn create_paths_encode_every_encrypted_field() {
        let file = encrypted_model();
        // `create` binds `value.<field>`; `create_with_id` reuses the same
        // param tokens; `create_or_find` binds `row.<field>`.
        for (method, receiver) in [
            ("create", "value"),
            ("create_with_id", "value"),
            ("create_or_find", "row"),
        ] {
            let body = method_body(&file, method);
            assert!(
                body.contains(&format!("{}(&{receiver}.token)", encode_call("token"))),
                "`{method}` must encode `token`: {body}"
            );
            assert!(
                body.contains(&format!(
                    "::core::option::Option::as_ref(&{receiver}.recovery)"
                )),
                "`{method}` must encode `recovery` through Option::as_ref: {body}"
            );
            assert!(
                body.contains(&format!("{}__v", encode_call("recovery"))),
                "`{method}` must encode `recovery`: {body}"
            );
            assert_eq!(
                body.matches("::djogi::DjogiError::field_codec_encode(")
                    .count(),
                2,
                "`{method}` must map encode errors for both encrypted fields: {body}"
            );
            for field in ["token", "recovery"] {
                assert!(
                    !body.contains(&format!(
                        "&{receiver}.{field}as&(dyn::djogi::__private::postgres_types::ToSql+::core::marker::Sync)"
                    )),
                    "`{method}` must never bind the plaintext of `{field}`: {body}"
                );
            }
            // The plaintext idempotency key still binds directly.
            assert!(
                body.contains(&format!(
                    "&{receiver}.request_keyas&(dyn::djogi::__private::postgres_types::ToSql+::core::marker::Sync)"
                )),
                "`{method}` binds the plain column directly: {body}"
            );
        }
    }

    #[test]
    fn accumulator_write_paths_encode_every_encrypted_field() {
        let file = encrypted_model();
        for method in ["bulk_create", "bulk_upsert"] {
            let body = method_body(&file, method);
            assert!(
                body.contains(&format!("{}(&row.token)", encode_call("token"))),
                "`{method}` must encode `token`: {body}"
            );
            assert!(
                body.contains(&format!("{}__v", encode_call("recovery"))),
                "`{method}` must encode `recovery`: {body}"
            );
        }
        let save = method_body(&file, "save");
        assert!(save.contains(&encode_call("token")), "{save}");
        assert!(save.contains(&encode_call("recovery")), "{save}");
    }

    /// Every bulk write validates before it can succeed on empty input:
    /// the upsert's conflict target goes through the shared preflight, and
    /// `bulk_update` validates its statement, ahead of the empty-input
    /// return.
    #[test]
    fn bulk_writes_validate_before_the_empty_input_return() {
        let file = encrypted_model();
        let upsert = method_body(&file, "bulk_upsert");
        let preflight = upsert
            .find("__bulk_upsert_preflight::<Self>(\"bulk_upsert\",conflict_cols,)?")
            .unwrap_or_else(|| panic!("bulk_upsert must call the preflight: {upsert}"));
        let empty = upsert
            .find("ifrows.is_empty()")
            .expect("empty-input return");
        assert!(preflight < empty, "{upsert}");
        let update = method_body(&file, "bulk_update");
        let check = update
            .find("__stmt.__validate(\"bulk_update\")?")
            .unwrap_or_else(|| panic!("bulk_update must validate: {update}"));
        let empty = update.find("if__empty{").expect("empty-input return");
        assert!(check < empty, "{update}");
    }

    /// The insecure tenant variants validate before they lift row security,
    /// so a refused operation never leaves `row_security = off` behind in
    /// the caller's transaction.
    #[test]
    fn insecure_bulk_writes_validate_before_lifting_row_security() {
        let file = expand_model(
            quote! { table = "tenant_secret_emit", pk = HeerId, tenant_key = "org_id" },
            quote! {
                #[derive(Clone)]
                pub struct TenantSecret {
                    pub org_id: String,
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted token",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub token: String,
                }
            },
        );
        let lift = "SETLOCALrow_security=off";
        let upsert = method_body(&file, "bulk_upsert_insecurely");
        let preflight = upsert
            .find("__bulk_upsert_preflight::<Self>(\"bulk_upsert_insecurely\",conflict_cols,)?")
            .unwrap_or_else(|| panic!("must call the preflight: {upsert}"));
        assert!(
            preflight < upsert.find(lift).expect("row-security lift"),
            "{upsert}"
        );
        let update = method_body(&file, "bulk_update_insecurely");
        let check = update
            .find("__stmt.__validate(\"bulk_update_insecurely\")?")
            .unwrap_or_else(|| panic!("must validate: {update}"));
        assert!(
            check < update.find(lift).expect("row-security lift"),
            "{update}"
        );
    }

    /// Every write method of a proxy refuses first — before any SQL, the
    /// row-security lift, a preflight or the empty-input return — when the
    /// table's storage owner publishes events; a model that owns its table
    /// carries no such refusal.
    #[test]
    fn every_write_of_a_proxy_refuses_first_when_its_owner_publishes_events() {
        let item = quote! {
            #[derive(Clone)]
            pub struct TenantView {
                pub org_id: String,
                pub label: String,
            }
        };
        let proxy = expand_model(
            quote! {
                table = "tenant_rows", pk = HeerId, tenant_key = "org_id",
                proxy_for = TenantRow
            },
            item.clone(),
        );
        for method in [
            "create",
            "save",
            "delete",
            "update_returning_pair",
            "delete_returning",
            "create_with_id",
            "bulk_create",
            "bulk_upsert",
            "bulk_update",
            "create_insecurely",
            "save_insecurely",
            "delete_insecurely",
            "delete_returning_insecurely",
            "update_returning_pair_insecurely",
            "bulk_create_insecurely",
            "bulk_upsert_insecurely",
            "bulk_update_insecurely",
        ] {
            let body = method_body(&proxy, method);
            let guard =
                format!("::djogi::__private::outbox::refuse_proxy_write::<Self>(\"{method}\")?;");
            let at = body
                .find(&guard)
                .unwrap_or_else(|| panic!("`{method}` must refuse first: {body}"));
            for later in [
                "SETLOCALrow_security=off",
                "__bulk_upsert_preflight",
                "is_empty()",
                "auto_set_tenant",
                "EventWriteScope",
            ] {
                if let Some(other) = body.find(later) {
                    assert!(
                        at < other,
                        "`{method}` runs `{later}` before refusing: {body}"
                    );
                }
            }
        }
        let owner = expand_model(
            quote! { table = "tenant_rows", pk = HeerId, tenant_key = "org_id" },
            item,
        );
        let text = owner.to_token_stream().to_string();
        assert!(!text.contains("refuse_proxy_write"), "{text}");
    }

    /// Every method of every `impl` block of the expansion: its name and
    /// its body without whitespace.
    fn methods(file: &syn::File) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for item in &file.items {
            let syn::Item::Impl(item_impl) = item else {
                continue;
            };
            for impl_item in &item_impl.items {
                if let syn::ImplItem::Fn(f) = impl_item {
                    let body = f.block.to_token_stream().to_string();
                    let body = body.chars().filter(|c| !c.is_whitespace()).collect();
                    out.push((f.sig.ident.to_string(), body));
                }
            }
        }
        out
    }

    /// A hook gets the context and can leave another tenant applied to it, so
    /// every hook call is followed by the tenant setup before the method does
    /// anything else with the database.
    #[test]
    fn every_hook_call_is_followed_by_tenant_setup() {
        const STATEMENT_CALLS: [&str; 5] = [
            "::__query_all_for_macros(",
            "::__query_opt_for_macros(",
            "::__query_one_for_macros(",
            "::__execute_for_macros(",
            "::emit_event(",
        ];
        const HOOKS: [&str; 6] = [
            "before_create",
            "after_create",
            "before_save",
            "after_save",
            "before_delete",
            "after_delete",
        ];
        let setup =
            "::__resync_tenant_for_macros(ctx,<Selfas::djogi::model::Model>::descriptor(),)";
        let item = |version: TokenStream| {
            quote! {
                #[derive(Clone)]
                pub struct Row {
                    pub org_id: String,
                    #version
                }
            }
        };
        let mut covered = std::collections::BTreeSet::new();
        for (attr, fields) in [
            (quote! { table = "rows", pk = HeerId, hooks }, quote! {}),
            (
                quote! { table = "rows", pk = HeerId, hooks, events },
                quote! { #[field(version)] pub version: i64, },
            ),
        ] {
            let context = attr.to_string();
            for (name, body) in methods(&expand_model(attr, item(fields))) {
                for hook in HOOKS {
                    let call = format!("ModelHooks>::{hook}(");
                    for (at, _) in body.match_indices(&call) {
                        let rest = &body[at..];
                        let statement = STATEMENT_CALLS.iter().filter_map(|c| rest.find(c)).min();
                        assert!(
                            rest.find(setup)
                                .is_some_and(|resync| statement.is_none_or(|s| resync < s)),
                            "`{name}` of `{context}` goes on after `{hook}` without the \
                             tenant setup: {rest}"
                        );
                        covered.insert((name.clone(), hook));
                    }
                }
            }
        }
        let expected = [
            ("create", "after_create"),
            ("create", "before_create"),
            ("delete", "after_delete"),
            ("delete", "before_delete"),
            ("delete_returning", "after_delete"),
            ("delete_returning", "before_delete"),
            ("save", "after_save"),
            ("save", "before_save"),
            ("update_returning_pair", "after_save"),
            ("update_returning_pair", "before_save"),
        ];
        let covered: Vec<(&str, &str)> = covered.iter().map(|(m, h)| (m.as_str(), *h)).collect();
        assert_eq!(covered, expected);
    }

    /// Every generated method that sends a statement sets the tenant up
    /// first, whether or not the model has a tenant key. The methods are
    /// found by the calls in their bodies, so a new one is covered as well.
    #[test]
    fn every_generated_statement_follows_tenant_setup() {
        const STATEMENT_CALLS: [&str; 6] = [
            "::__query_all_for_macros(",
            "::__query_opt_for_macros(",
            "::__query_one_for_macros(",
            "::__execute_for_macros(",
            "::generate_many(",
            "::raw_",
        ];
        let setup =
            "::__auto_set_tenant_for_macros(ctx,<Selfas::djogi::model::Model>::descriptor(),)";
        // The row-security statement of an `_insecurely` method reads no
        // table and may precede the setup.
        let row_security = "RawAccessExt::raw_execute(ctx,\"SETLOCALrow_security=off\",&[],)";
        let row_security_inline = row_security.replace("&[],)", "&[])");
        let plain = || {
            quote! {
                #[derive(Clone)]
                pub struct Row {
                    pub org_id: String,
                    pub label: String,
                }
            }
        };
        let versioned = quote! {
            #[derive(Clone)]
            pub struct Row {
                pub org_id: String,
                #[field(version)]
                pub version: i64,
            }
        };
        let mut covered = std::collections::BTreeSet::new();
        for (attr, item) in [
            (
                quote! { table = "rows", pk = HeerId, idempotency_key = "label" },
                plain(),
            ),
            (quote! { table = "rows", pk = Serial }, plain()),
            (
                quote! { table = "rows", pk = HeerId, events, hooks },
                plain(),
            ),
            (
                quote! { table = "rows", pk = HeerId, tenant_key = "org_id" },
                plain(),
            ),
            (quote! { table = "rows", pk = HeerId }, versioned),
        ] {
            let context = attr.to_string();
            for (name, body) in methods(&expand_model(attr, item)) {
                let body = body
                    .replace(row_security, "")
                    .replace(&row_security_inline, "");
                let Some(statement) = STATEMENT_CALLS.iter().filter_map(|c| body.find(c)).min()
                else {
                    continue;
                };
                assert!(
                    body.find(setup).is_some_and(|at| at < statement),
                    "`{name}` of `{context}` sends a statement without tenant setup: {body}"
                );
                covered.insert(name);
            }
        }
        let expected = [
            "bulk_create",
            "bulk_create_insecurely",
            "bulk_upsert",
            "bulk_upsert_insecurely",
            "create",
            "create_or_find",
            "create_with_id",
            "delete",
            "delete_returning",
            "get",
            "refresh_from_db",
            "save",
            "update_returning_pair",
        ];
        assert_eq!(covered.into_iter().collect::<Vec<_>>(), expected);
    }

    /// Every string literal in `tokens`, in emission order.
    fn string_literals(tokens: TokenStream, out: &mut Vec<String>) {
        for tree in tokens {
            match tree {
                proc_macro2::TokenTree::Group(group) => string_literals(group.stream(), out),
                proc_macro2::TokenTree::Literal(lit) => {
                    if let Ok(syn::Lit::Str(s)) = syn::parse_str::<syn::Lit>(&lit.to_string()) {
                        out.push(s.value());
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn raw_identifier_fields_never_reach_generated_sql() {
        let expanded = crate::model::expand(
            quote! { table = "raw_ident_emit", pk = HeerId, idempotency_key = "type" },
            quote! {
                #[derive(Clone)]
                pub struct RawIdentEmit {
                    #[field(unique)]
                    pub r#type: String,
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted raw-identifier field",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub r#ref: Option<String>,
                    pub r#move: djogi::Tracked<u8>,
                }
            },
        );
        let rendered = expanded.to_string();
        assert!(!rendered.contains("compile_error"), "{rendered}");
        let mut literals = Vec::new();
        string_literals(expanded, &mut literals);
        let sql: Vec<&String> = literals
            .iter()
            .filter(|l| l.contains("INSERT INTO") || l.contains("UPDATE") || l.contains("SELECT"))
            .collect();
        assert!(!sql.is_empty(), "expansion must contain SQL literals");
        for literal in &literals {
            assert!(
                !literal.contains("r#"),
                "a generated string literal carries a raw-identifier prefix: {literal:?}"
            );
        }
        assert!(
            literals.iter().any(|l| l
                == "INSERT INTO raw_ident_emit (type, ref, move) VALUES ($1, $2, $3) \
                    RETURNING id, created_at, updated_at, type, ref, move"),
            "{literals:#?}"
        );
        assert!(
            literals
                .iter()
                .any(|l| l.contains("ON CONFLICT (type) DO NOTHING")),
            "{literals:#?}"
        );
        assert!(
            literals
                .iter()
                .any(|l| l.contains("type = EXCLUDED.type, ref = EXCLUDED.ref")),
            "{literals:#?}"
        );
    }

    #[test]
    fn models_without_encrypted_fields_emit_no_codec_code() {
        let file = expand_model(
            quote! { table = "plain_box_emit", pk = HeerId },
            quote! {
                #[derive(Debug, Clone)]
                pub struct PlainBox {
                    pub title: String,
                    pub note: Option<String>,
                }
            },
        );
        for method in [
            "create",
            "create_with_id",
            "save",
            "bulk_create",
            "bulk_upsert",
        ] {
            let body = method_body(&file, method);
            assert!(!body.contains("FieldCodec"), "`{method}`: {body}");
            assert!(!body.contains("__ENCRYPTED_COLS"), "`{method}`: {body}");
        }
    }

    #[test]
    fn old_new_returning_alias_matches_runtime_prefix_contract() {
        assert_eq!(old_new_returning_alias("__djogi_old__", 3, "title"), "o3");
        assert_eq!(old_new_returning_alias("__djogi_new__", 3, "title"), "n3");
        assert_eq!(
            old_new_returning_alias("rel_owner_id.", 3, "title"),
            "rel_owner_id.title"
        );
    }

    #[test]
    fn build_old_new_returning_suffix_uses_compact_old_and_new_aliases() {
        let cols = ["id", "title"];
        let sql = build_old_new_returning_suffix(&cols, true);

        assert!(
            sql.contains("RETURNING WITH (OLD AS __djogi_old, NEW AS __djogi_new)"),
            "missing RETURNING WITH clause: {sql}"
        );
        assert!(sql.contains("__djogi_old.id AS \"o0\""), "{sql}");
        assert!(sql.contains("__djogi_old.title AS \"o1\""), "{sql}");
        assert!(sql.contains("__djogi_new.id AS \"n0\""), "{sql}");
        assert!(sql.contains("__djogi_new.title AS \"n1\""), "{sql}");
    }

    #[test]
    fn build_old_new_returning_suffix_uses_old_only_shape_for_delete() {
        let cols = ["id", "title"];
        let sql = build_old_new_returning_suffix(&cols, false);

        assert!(
            sql.contains("RETURNING WITH (OLD AS __djogi_old)"),
            "missing delete RETURNING WITH clause: {sql}"
        );
        assert!(sql.contains("__djogi_old.id AS \"o0\""), "{sql}");
        assert!(sql.contains("__djogi_old.title AS \"o1\""), "{sql}");
        assert!(
            !sql.contains("__djogi_new."),
            "delete suffix must not include NEW projection: {sql}"
        );
    }
}
