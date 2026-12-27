//! Re-exports sassi cache primitives so adopters can `use djogi::cache::*;`
//! without an explicit sassi dep in their Cargo.toml.
//! Spec: `docs/spec/maahi/caching.md` ("Why sassi").
//! # Why this module exists
//! Wires sassi's typed in-memory pool (`Punnu<T>`) into djogi
//! as the canonical L1 cache. Adopter code that constructs a `Punnu`,
//! observes `PunnuEvent`s, attaches an L2 [`CacheBackend`], or composes
//! `MemQ` scopes only ever needs `djogi` in their `Cargo.toml`
//! reaching for sassi types directly through `djogi::cache::*`. The
//! framework absorbs the dependency, and the macro layer emits
//! `Cacheable` impls without forcing adopters to learn the sassi
//! crate name.
//! # What this module does NOT export
//! The `sassi-macros::Cacheable` derive is intentionally NOT re-exported.
//! Djogi has its own `#[model]` which auto-emits
//! the `Cacheable` impl through `sassi-codegen`. Re-exporting
//! `sassi::Cacheable` (the derive) would create
//! two ways to reach the same trait impl and tempt adopters into mixing
//! the two surfaces. The trait alone is re-exported here; the derive
//! flows through `#[model]` only.
//! # Macro routing
//! Macro-emitted code never spells
//! `::sassi::*` paths directly — `crate::types` re-exports `Cacheable`,
//! `DeltaSyncCacheable`, `MonotonicWatermark`, and `BasicPredicate` so
//! The emitted impls write `::djogi::types::Cacheable for …` instead.
//! This module is the adopter-facing surface; `crate::types` is the
//! macro-emission target. Both paths resolve to the same sassi types.
//! # Djogi does not cache models encrypted at rest
//! A cached row is a decoded model, so a model with a field encrypted at
//! rest would hold that field's plaintext in the cache, and an L2 backend,
//! an export or a restore would write it outside the process. Djogi
//! therefore manages a Sassi cache only for models that implement
//! [`CacheEligible`], which Djogi supplies, through a blanket impl, for the
//! models `#[model]` classifies as storing no encrypted column. See
//! [`CacheEligible`] for the entry points it gates; it does not govern
//! caches application code manages itself.

// `Cacheable` (the TRAIT) is imported from `sassi::cacheable::Cacheable`,
// not `sassi::Cacheable` — the latter glob-resolves to BOTH the trait
// and `sassi_macros::Cacheable` (the derive macro), because sassi
// re-exports both under the same identifier (`sassi/src/lib.rs:78` for
// the trait, `sassi/src/lib.rs:97` for the derive). Routing through
// the module path `sassi::cacheable` yields just the trait — the
// derive lives in `sassi_macros` and never enters this re-export tree.
// This honours the "do not re-export the derive" pledge in the module
// doc above.
pub use sassi::cacheable::Cacheable;
pub use sassi::{
    BackendInvalidation, BackendInvalidationStream, BackendKeyspace, BasicPredicate, CacheBackend,
    DeltaApplyStats, DeltaPunnuFetcher, DeltaQuery, DeltaRefreshHandle, DeltaResult,
    DeltaSyncCacheable, EventReason, FetchError, InsertError, InvalidationReason, MemQ,
    MonotonicWatermark, OnConflict, Punnu, PunnuBuilder, PunnuConfig, PunnuEvent, PunnuMetrics,
    PunnuScope, RefreshHandle, Sassi, TenantKey, UpdateResult,
};

// 4 — boot-time `Sassi` registration via inventory.
// `SassiBootHook` is the newtype `#[model]`-emitted
// `inventory::submit!` blocks deposit. `DjogiContext::from_pool` (and
// `from_connection`) walk `inventory::iter::<SassiBootHook>()` once and
// freeze the result into `Arc<Sassi>`.
// Re-exported at the crate root (`djogi::SassiBootHook`) so macro-emitted
// code can spell `::djogi::SassiBootHook`.
// GH #125 — `SassiBootHook` is link-time machinery, not adopter-facing
// API. Hide both the module path and the re-export so `cargo doc` does
// not surface the inventory wiring through `djogi::cache::*`.
#[doc(hidden)]
pub mod column;
pub use column::CacheColumn;

mod schema;
pub use djogi_macros::CacheSchema;
pub use sassi::wire::schema;
pub use schema::CacheSchema;

#[doc(hidden)]
pub mod boot;
#[doc(hidden)]
pub use boot::SassiBootHook;

/// A model whose decoded rows Djogi may hold in a Sassi cache.
///
/// # What
/// `#[model]` classifies every model's storage for the cache: a model with
/// a primary key that declares no field encrypted at rest is *eligible*,
/// and gets the [`Cacheable`], [`DeltaSyncCacheable`] and
/// [`DjogiDeltaSyncMeta`] impls and the boot hook that registers a
/// `Punnu<T>` on every top-level [`DjogiContext`](crate::DjogiContext).
/// `CacheEligible` is implemented — by Djogi, for every such model — exactly
/// when that classification is eligible and the model is [`Cacheable`].
/// Every Djogi cache entry point requires it:
///
/// - [`DjogiContext::punnu`](crate::DjogiContext::punnu) and
///   [`DjogiContext::use_punnu`](crate::DjogiContext::use_punnu) (lookup);
/// - [`QuerySet::cache`](crate::QuerySet::cache) and
///   [`PortableQuerySet::cache`](crate::PortableQuerySet::cache)
///   (attachment, and the row population behind them);
/// - [`QuerySet::refresh_into`](crate::QuerySet::refresh_into) and
///   [`PortableQuerySet::refresh_into`](crate::PortableQuerySet::refresh_into)
///   (delta refresh);
///
/// and the generated `save` / `delete` invalidation runs only for models
/// that implement it.
///
/// # Why models encrypted at rest are excluded
/// A cache holds decoded rows. For a model with a
/// `#[field(protected(codec = "..."))]` field — or a proxy that maps such a
/// column — every cached row would carry the decrypted value, and Sassi can
/// serialize entries to an L2 backend, export them and restore them, which
/// would write the plaintext outside the process. For such a generated
/// model `#[model]` therefore emits none of the cache impls and Djogi
/// registers no `Punnu`. Its
/// ordinary queries, CRUD and field handles are unaffected; `#[model]`
/// gives it an inherent `fields()` constructor in place of
/// `Cacheable::fields()`.
///
/// A proxy that maps only plain columns of a table with encrypted columns
/// decodes no encrypted value and stays eligible.
///
/// # Classification
/// The eligibility is the classification `#[model]` generated:
/// `CacheEligible` has a supertrait that no path outside Djogi names,
/// implemented for models whose classification is eligible. For a model
/// `#[model]` generates, a hand-written `impl CacheEligible for Model {}`
/// therefore fails to compile (for an ineligible model the supertrait is
/// unsatisfied; for an eligible one the impl already exists), and an
/// independent [`Cacheable`] impl on the same generated type — which only
/// satisfies Sassi — does not change that classification. The
/// classification is macro support: hand-implementing Djogi's macro-support
/// traits for a type `#[model]` did not generate is outside the supported
/// surface. The gate does not govern caches application code manages
/// itself — a `Punnu` it builds and fills directly, say. Use the trait as a
/// bound for generic code that caches models:
///
/// ```ignore
/// use djogi::cache::CacheEligible;
///
/// fn warm<T: CacheEligible + Clone>(ctx: &djogi::DjogiContext) -> bool {
///     ctx.punnu::<T>().is_some()
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not cached by Djogi",
    label = "`{Self}` does not implement `CacheEligible`",
    note = "`#[model]` makes a model cache-eligible only when it has a primary key and stores \
            no field encrypted at rest: a cached row would hold the decrypted value"
)]
pub trait CacheEligible: crate::model::Model + Cacheable + sealed::Sealed {}

impl<T> CacheEligible for T where T: crate::model::Model + Cacheable + sealed::Sealed {}

/// The cache classifications `#[model]` gives a model's storage, through
/// [`StorageModel::CacheClassification`](crate::storage_identity::StorageModel::CacheClassification).
/// Generated code names them through `::djogi::__private`; they carry no
/// values.
#[doc(hidden)]
pub mod classification {
    /// The model's decoded rows may be cached: it has a primary key and
    /// maps no field encrypted at rest.
    #[derive(Debug)]
    pub enum Eligible {}
    /// Djogi does not cache the model's decoded rows.
    #[derive(Debug)]
    pub enum Ineligible {}
}

/// The seal of [`CacheEligible`]. The module is private, so no path outside
/// this crate names its traits: `Sealed`'s only impl is the one below, for
/// models whose storage classification is [`classification::Eligible`]
/// — the only type implementing `EligibleClassification`. The
/// classification is macro support `#[model]` generates, so the seal
/// decides for the types `#[model]` generates; a hand-written
/// `StorageModel` impl is outside the supported surface.
mod sealed {
    use crate::storage_identity::StorageModel;

    pub trait Sealed {}

    impl<T> Sealed for T
    where
        T: StorageModel,
        T::CacheClassification: EligibleClassification,
    {
    }

    #[diagnostic::on_unimplemented(
        message = "the model is not cached by Djogi: `#[model]` classified its storage as \
                   `{Self}`",
        label = "classified `{Self}`",
        note = "`#[model]` makes a model cache-eligible only when it has a primary key and stores \
                no field encrypted at rest: a cached row would hold the decrypted value; a \
                hand-written `Cacheable` or `CacheEligible` impl does not change that"
    )]
    pub trait EligibleClassification {}

    impl EligibleClassification for super::classification::Eligible {}
}

/// SQL column name that carries the delta-sync watermark for a
/// `#[model]`-annotated struct.
/// # What
/// `DjogiDeltaSyncMeta` is auto-emitted by `#[model]` alongside
/// `Cacheable` and `DeltaSyncCacheable`. It surfaces the column name
/// corresponding to `DeltaSyncCacheable::watermark()` so the
/// `DjogiDeltaFetcher` (5) can emit
/// `WHERE <col> >= $since` SQL on every tick without string literals in
/// framework internals.
/// # Relationship to `DeltaSyncCacheable`
/// `DeltaSyncCacheable::watermark()` returns the Rust value;
/// `DjogiDeltaSyncMeta::WATERMARK_COLUMN` names the Postgres column that
/// stores that value. The two are always consistent because the macro
/// emits both from the same `watermark_field` attribute (or its
/// `updated_at` default).
/// # Macro routing
/// Macro-emitted `impl` blocks route
/// through `::djogi::cache::DjogiDeltaSyncMeta`, never `::sassi::*`.
pub trait DjogiDeltaSyncMeta {
    /// The Postgres column name used as the delta-sync watermark.
    /// Interpolated directly into
    /// `SELECT … FROM t WHERE {col} >= $n ORDER BY {col}` SQL text
    /// (where `{col}` is this constant's value). The name must be a valid
    /// Postgres identifier; the `#[model]` field-name validator enforces this
    /// at macro time.
    const WATERMARK_COLUMN: &'static str;
}
