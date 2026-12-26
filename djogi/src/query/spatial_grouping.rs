//! Spatial grouping — typed group-key newtypes and helpers for spatial
//! GROUP BY paths (region grouping, DBSCAN clustering, geohash bucketing).
//! Key types: [`RegionKey<R>`], [`ClusterId`], [`GeohashKey`].
//! Builder helpers: [`ClusterRadius`], [`GeohashPrecision`].
//! # Why this module exists
//! Spatial GROUP BY operations share structure with plain GROUP BY (keys +
//! aggregates + HAVING + ORDER BY) but derive the group key from a spatial
//! JOIN (`ST_Covers(r.geo, t.geo)`) rather than a plain `GROUP BY col`.
//! This module provides the typed wrappers that carry that structural
//! difference without leaking SQL into the caller.
//! # IntoGroupKeyTuple placement
//! `IntoGroupKeyTuple` is defined in `grouped.rs` with a `pub(crate)`
//! `sealed::Sealed` super-trait. The crate-level seal lets the spatial key
//! impls for `RegionKey<R>`, `ClusterId`, and `GeohashKey` live alongside
//! their type definitions in this file rather than in `grouped.rs` — the
//! seal still bars downstream crates from implementing the trait.
//! # Feature gate
//! Everything in this module is behind the `spatial` feature flag.

#![cfg(feature = "spatial")]

use crate::model::Model;
use crate::pg::accumulator::SqlAccumulator;
use crate::query::grouped::{IntoGroupKeyTuple, sealed};
use crate::query::{PortablePredicateError, ProtectedOperandError, QuerySet};
use std::marker::PhantomData;
use std::sync::Arc;

// ── SpatialJoinSpec ─────────────────────────────────────────────────────────

/// Parameters captured at `group_by_region` call time. The SQL builder reads
/// these to emit the LEFT JOIN clause and the GROUP BY target.
/// The column names come from the models' descriptors, never from user
/// input; the region queryset's values are bound as parameters.
/// This type is internal to `djogi` — it is not constructed or inspected by
/// user code. Only `group_by_region` produces it; only the SQL builder reads it.
#[derive(Debug, Clone)]
pub(crate) struct SpatialJoinSpec {
    /// Column name on the data model (`T`) that holds the geometry value
    /// (e.g. `"location"`).
    pub(crate) t_geo_col: &'static str,
    /// The regions the statement joins, visible as [`REGION_ALIAS`].
    pub(crate) regions: RegionRows,
    /// Column name on `R` that holds the region geometry
    /// (e.g. `"boundary"`).
    pub(crate) r_geo_col: &'static str,
    /// Primary key column name on `R` (e.g. `"id"`). Becomes the GROUP BY
    /// target and the first SELECT column.
    pub(crate) r_pk_col: &'static str,
    /// Storage of the region model `R`, for operand validation of its
    /// columns.
    pub(crate) r_storage: crate::storage_identity::TableStorage,
}

/// What the grouped builder needs of a region queryset. The builder is
/// generic only over the grouped model, so it holds the queryset as a trait
/// object.
trait RegionSource: Send + Sync {
    fn check(&self) -> Result<(), ProtectedOperandError>;
    fn push(&self, acc: &mut SqlAccumulator) -> Result<(), PortablePredicateError>;
}

impl<R: Model> RegionSource for QuerySet<R> {
    fn check(&self) -> Result<(), ProtectedOperandError> {
        crate::query::protected::check_queryset(self)
    }

    fn push(&self, acc: &mut SqlAccumulator) -> Result<(), PortablePredicateError> {
        crate::query::sql::push_rows_as(acc, self, Some(REGION_ALIAS))
    }
}

/// The region queryset of a region join. Its filter, `distinct`, ordering
/// with `limit` / `offset` and row lock decide which regions a row can
/// match.
#[derive(Clone)]
pub(crate) struct RegionRows(Arc<dyn RegionSource>);

impl RegionRows {
    pub(crate) fn of<R: Model>(regions: QuerySet<R>) -> Self {
        Self(Arc::new(regions))
    }

    /// Validate the region queryset's operands in the region model's scope.
    pub(crate) fn check(&self) -> Result<(), ProtectedOperandError> {
        self.0.check()
    }

    /// Push the regions as the `FROM` item `<regions> AS r`.
    pub(crate) fn push(&self, acc: &mut SqlAccumulator) -> Result<(), PortablePredicateError> {
        self.0.push(acc)
    }
}

impl std::fmt::Debug for RegionRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegionRows").finish_non_exhaustive()
    }
}

/// The alias a spatial grouping gives the grouped model's table
/// (`FROM <table> AS t`).
pub(crate) const DATA_ALIAS: &str = "t";

/// The alias a region join gives the region table (`LEFT JOIN <region> AS
/// r`).
pub(crate) const REGION_ALIAS: &str = "r";

/// The column DBSCAN clustering materialises in its inner query
/// (`ST_ClusterDBSCAN(...) OVER () AS cluster_id`), which the outer grouped
/// clauses read and group by.
pub(crate) const CLUSTER_ID_COLUMN: &str = "cluster_id";

impl SpatialJoinSpec {
    /// The operand scope the grouped query's filter on `T` renders into
    /// under this region join: the data table under [`DATA_ALIAS`], whose
    /// column names the statement qualifies with that alias, and the region
    /// table under [`REGION_ALIAS`] — the aliases
    /// `build_spatial_join_grouped_select` gives them, which hide both
    /// table names. A bare outer reference to a column only the region
    /// declares resolves there; one both declare is ambiguous. The grouped
    /// terminal validates the filter in this scope and the builder renders
    /// the `WHERE` from it.
    pub(crate) fn filter_scope<T: crate::model::Model>(
        &self,
    ) -> crate::query::protected::OperandScope {
        use crate::query::protected::{FieldNames, OperandScope, Relation};
        OperandScope::new(
            T::__djogi_table_storage(),
            vec![
                Relation::model_as::<T>(DATA_ALIAS),
                Relation::table_as(REGION_ALIAS, self.r_storage),
            ],
            FieldNames::Qualified(DATA_ALIAS),
        )
    }

    /// Validate the region queryset's operands and the region model's
    /// geometry and key columns against its encrypted columns.
    pub(crate) fn check_region_operands(&self) -> Result<(), crate::query::ProtectedOperandError> {
        self.regions.check()?;
        let scope = crate::query::protected::OperandScope::root(self.r_storage);
        for column in [self.r_geo_col, self.r_pk_col] {
            crate::query::protected::check_column(
                &scope,
                column,
                crate::query::OperandUse::Grouping,
            )?;
        }
        Ok(())
    }
}

// ── RegionKey<R> ─────────────────────────────────────────────────────────────

/// Group key produced by [`QuerySet::group_by_region`] /
/// [`QuerySet::count_by_region`].
/// - `Some(pk)` — the row fell inside region `R` with that primary key.
/// - `None` — the row matched no region (LEFT JOIN semantics; the
///   "unassigned" bucket so rows outside all known regions are not silently
///   dropped).
/// # Type parameter
/// `R` is the region model — any type that implements [`Model`]. The primary
/// key type is `R::Pk`.
#[derive(Debug, Clone, PartialEq)]
pub struct RegionKey<R: Model> {
    /// Primary key of the region this row was matched to, or `None` for the
    /// unassigned bucket (no containing region).
    pub region_pk: Option<R::Pk>,
    /// Primary key column name on `R` — carried internally so
    /// `IntoGroupKeyTuple::push_select_columns` and
    /// `push_group_by_columns` can emit `r.<pk-col>` without extra
    /// parameters. Set by `group_by_region`; `None` in the decoded output
    /// produced by `decode_tuple` (the decoded value is a plain
    /// user-facing key, not a query sentinel).
    pub(crate) r_pk_col: Option<&'static str>,
    pub(crate) _phantom: PhantomData<fn() -> R>,
}

// ── ClusterRadius ─────────────────────────────────────────────────────────────

/// Radius for [`QuerySet::cluster_by_proximity`] — DBSCAN's `eps` parameter.
/// # Choosing a radius
/// `meters(n)` converts to degrees using the equatorial approximation
/// (111 320 m/degree). For high-latitude precision, supply a precomputed
/// degree value with `degrees(n)` instead.
/// # `min_points`
/// The `min_points` builder sets DBSCAN's `minpoints` threshold — the minimum
/// number of points within `eps` of a point for that point to be a *core
/// point*. Points that are reachable from a core point but not core themselves
/// are *border points*; remaining points are *noise* (exposed as
/// `ClusterId(None)`). Default is `1` (every isolated point becomes its own
/// single-member cluster; nothing is noise).
/// # Example
/// ```ignore
/// // Cluster stores within 500 m, requiring at least 3 nearby stores
/// // for a point to anchor a cluster.
/// let radius = ClusterRadius::meters(500.0).min_points(3);
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ClusterRadius {
    /// DBSCAN `eps` parameter in degrees (computed from meters at construction).
    pub(crate) eps_degrees: f64,
    /// DBSCAN `minpoints` parameter. Default `1`.
    /// Typed as `i32` to match the PostGIS `ST_ClusterDBSCAN(geometry, float8,
    /// integer)` signature directly — no cast, no silent wrap on overflow.
    pub(crate) minpoints: i32,
}

impl ClusterRadius {
    /// Build a `ClusterRadius` from a distance in **metres**.
    /// Converts using the equatorial approximation `1 degree ≈ 111 320 m`,
    /// derived from `(2 · π · R_earth) / 360` with the WGS84 equatorial radius
    /// `R_earth = 6 378 137 m`. Accuracy degrades with latitude — at 60° the
    /// longitudinal degree is only ~55 660 m. For high-latitude datasets or
    /// when exact metre semantics matter, prefer [`ClusterRadius::degrees`]
    /// with a precomputed value.
    pub fn meters(m: f64) -> Self {
        const METERS_PER_DEGREE: f64 = 111_320.0;
        Self {
            eps_degrees: m / METERS_PER_DEGREE,
            minpoints: 1,
        }
    }

    /// Build a `ClusterRadius` from a distance in **degrees** directly.
    /// Use this when you have a precomputed degree value or when metre-based
    /// conversion is not accurate enough for your latitude.
    pub fn degrees(d: f64) -> Self {
        Self {
            eps_degrees: d,
            minpoints: 1,
        }
    }

    /// Set the DBSCAN `minpoints` threshold (builder pattern, consumes `self`).
    /// Points with fewer than `n` neighbours within `eps` are *noise*
    /// (`ClusterId(None)`). Default is `1`.
    /// Typed as `i32` to match `ST_ClusterDBSCAN`'s `integer` parameter
    /// passing a negative or zero value makes PostGIS reject the query at
    /// execution time.
    pub fn min_points(mut self, n: i32) -> Self {
        self.minpoints = n;
        self
    }
}

// ── GeohashPrecision ──────────────────────────────────────────────────────────

/// Precision level for [`QuerySet::bucket_by_cell`] geohash bucketing.
/// Geohash encodes a geographic point as a short string where longer strings
/// represent smaller, more precise grid cells:
/// | Precision | Cell size (approx) |
/// |---|---|
/// | P1 | 5 000 km × 5 000 km (continent) |
/// | P3 | 156 km × 156 km (city region) |
/// | P5 | 4.9 km × 4.9 km (district) |
/// | P7 | 153 m × 153 m (street block) |
/// | P9 | 4.8 m × 4.8 m (building) |
/// | P12 | sub-metre |
/// `P5` is a popular default for heatmaps and sharding use cases.
/// This enum is `#[non_exhaustive]` — future PostGIS versions may support
/// precision levels beyond 12, and Djogi reserves the right to add variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GeohashPrecision {
    /// 1-character geohash (~5 000 km cells).
    P1,
    /// 2-character geohash (~1 250 km cells).
    P2,
    /// 3-character geohash (~156 km cells).
    P3,
    /// 4-character geohash (~39 km cells).
    P4,
    /// 5-character geohash (~4.9 km cells).
    P5,
    /// 6-character geohash (~1.2 km cells).
    P6,
    /// 7-character geohash (~153 m cells).
    P7,
    /// 8-character geohash (~38 m cells).
    P8,
    /// 9-character geohash (~4.8 m cells).
    P9,
    /// 10-character geohash (~1.2 m cells).
    P10,
    /// 11-character geohash (~15 cm cells).
    P11,
    /// 12-character geohash (sub-metre cells).
    P12,
}

impl GeohashPrecision {
    /// Return the integer precision value passed to `ST_GeoHash`.
    pub(crate) fn as_i32(self) -> i32 {
        match self {
            Self::P1 => 1,
            Self::P2 => 2,
            Self::P3 => 3,
            Self::P4 => 4,
            Self::P5 => 5,
            Self::P6 => 6,
            Self::P7 => 7,
            Self::P8 => 8,
            Self::P9 => 9,
            Self::P10 => 10,
            Self::P11 => 11,
            Self::P12 => 12,
        }
    }
}

// ── ClusterId ─────────────────────────────────────────────────────────────────

/// Group key produced by [`QuerySet::cluster_by_proximity`].
/// - `ClusterId(Some(id))` — the row belongs to cluster `id`. Ids are
///   assigned by PostGIS `ST_ClusterDBSCAN` and are dense non-negative
///   integers starting at `0`, but their values should not be interpreted
///   beyond "same id ⟹ same cluster".
/// - `ClusterId(None)` — the row is a *noise point*: isolated, with fewer
///   than `minpoints` neighbours within `eps`. Only possible when
///   `ClusterRadius::min_points(n)` is set to `n > 1`.
/// # When `None` appears
/// With `ClusterRadius::meters(500.0)` (default `min_points = 1`), every
/// point is always a core point of its own cluster, so `None` is never
/// produced. Increase `min_points` to push sparse / isolated points into the
/// noise bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterId(pub Option<i32>);

// ── GeohashKey ────────────────────────────────────────────────────────────────

/// Group key produced by [`QuerySet::bucket_by_cell`].
/// Holds the geohash string at the chosen [`GeohashPrecision`], wrapped in
/// `Option` for symmetry with [`ClusterId`] and to handle the NULL case:
/// - `GeohashKey(Some(h))` — the row's geography column had a value, and
///   `ST_GeoHash` produced the geohash string `h`.
/// - `GeohashKey(None)` — the row's geography column was SQL `NULL`
///   (`Option<G>` field). `ST_GeoHash(NULL, _)` returns `NULL`, and these
///   rows land in a single `None` bucket.
///   Non-nullable geography columns (no `Option<G>`) never produce `None`.
/// # Interpreting the key
/// Geohash strings are prefix-ordered: `"dr5r"` falls inside the coarser cell
/// `"dr5"`, which falls inside `"dr"`, etc. You can therefore perform
/// coarser-grained re-aggregation by truncating the key string on the client
/// side without re-querying.
/// # Example
/// ```ignore
/// let buckets: Vec<(GeohashKey, i64)> = Store::objects()
///     .bucket_by_cell(|f| f.location(), GeohashPrecision::P5)
///     .annotate(|f| f.id.count_star())
///     .fetch_all(&mut ctx).await?;
///
/// for (key, count) in &buckets {
///     match &key.0 {
///         Some(h) => println!("{h}: {count} stores"),
///         None => println!("(no location): {count} stores"),
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct GeohashKey(pub Option<String>);

// ── ClusterSpec / GeohashSpec ─────────────────────────────────────────────────

/// Internal parameters captured at `cluster_by_proximity` call time.
/// Consumed by the SQL builder to emit the `ST_ClusterDBSCAN` window call.
/// Not part of the public API — constructed only by `cluster_by_proximity`;
/// read only by the SQL builder.
#[derive(Debug, Clone)]
pub(crate) struct ClusterSpec {
    /// Column name on the data model that holds the geometry value
    /// (e.g. `"location"`). Always a `&'static str` from `FieldRef::column`.
    pub(crate) t_geo_col: &'static str,
    /// DBSCAN radius in degrees.
    pub(crate) eps_degrees: f64,
    /// DBSCAN `minpoints` parameter — matches PostGIS `integer` signature.
    pub(crate) minpoints: i32,
}

/// Internal parameters captured at `bucket_by_cell` call time.
/// Consumed by the SQL builder to emit the `ST_GeoHash` scalar call.
/// Not part of the public API — constructed only by `bucket_by_cell`;
/// read only by the SQL builder.
#[derive(Debug, Clone)]
pub(crate) struct GeohashSpec {
    /// Column name on the data model that holds the geometry value.
    pub(crate) t_geo_col: &'static str,
    /// Geohash precision level (1..=12).
    pub(crate) precision: i32,
}

// ── IntoGroupKeyTuple impls for the spatial key types ───────────────────────
// These were previously stranded in `grouped.rs` because the `sealed::Sealed`
// trait was module-private. Now that the seal is `pub(crate)`, each spatial
// key owns its impl alongside its type definition.

// RegionKey: `r.<pk-col>` group / select column derived from the JOIN target.
// `r_pk_col` is `Some` on the sentinel value stored in `GroupedQuerySet::keys`
// (set by `group_by_region`) and `None` on the decoded output produced by
// `decode_tuple` — the user-facing value needs no column name.

impl<R: Model> sealed::Sealed for RegionKey<R> {}

impl<R: Model> IntoGroupKeyTuple for RegionKey<R>
where
    R::Pk: for<'a> postgres_types::FromSql<'a> + Send + Unpin + 'static,
{
    fn __check_operands(
        &self,
        _scope: &crate::query::protected::OperandScope,
    ) -> Result<(), crate::query::ProtectedOperandError> {
        // The key is computed from the grouped query's spatial source
        // column, which the grouped terminal checks; it names no other
        // model column.
        Ok(())
    }

    type Decoded = RegionKey<R>;

    fn push_group_by_columns(&self, acc: &mut SqlAccumulator) {
        let col = self
            .r_pk_col
            .expect("RegionKey::push_group_by_columns called on a decoded key (r_pk_col is None)");
        acc.push_sql("r.");
        acc.push_sql(col);
    }

    fn push_select_columns(&self, acc: &mut SqlAccumulator) {
        let col = self
            .r_pk_col
            .expect("RegionKey::push_select_columns called on a decoded key (r_pk_col is None)");
        acc.push_sql("r.");
        acc.push_sql(col);
        acc.push_sql(" AS rk0");
    }

    fn __computed_outputs(&self) -> &'static [&'static str] {
        &["rk0"]
    }

    fn decode_tuple(row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error> {
        let region_pk: Option<R::Pk> = row.try_get::<_, Option<R::Pk>>(0)?;
        Ok(RegionKey {
            region_pk,
            r_pk_col: None,
            _phantom: PhantomData,
        })
    }
}

// ClusterId: column 0 of the grouped row is the `cluster_id` alias from the
// `ST_ClusterDBSCAN` window call — `Option<i32>` because DBSCAN noise points
// receive a NULL cluster id.

impl sealed::Sealed for ClusterId {}

impl IntoGroupKeyTuple for ClusterId {
    fn __check_operands(
        &self,
        _scope: &crate::query::protected::OperandScope,
    ) -> Result<(), crate::query::ProtectedOperandError> {
        // The key is computed from the grouped query's spatial source
        // column, which the grouped terminal checks; it names no other
        // model column.
        Ok(())
    }

    type Decoded = ClusterId;

    fn push_group_by_columns(&self, acc: &mut SqlAccumulator) {
        acc.push_sql(CLUSTER_ID_COLUMN);
    }

    fn push_select_columns(&self, _acc: &mut SqlAccumulator) {
        // `cluster_by_proximity` always routes through
        // `build_cluster_grouped_select`, which emits its own
        // `ST_ClusterDBSCAN(...) OVER () AS cluster_id` expression and never
        // calls this method. Panic loudly so a future refactor that
        // accidentally routes ClusterId through the plain
        // `build_grouped_annotated_select` path fails fast instead of
        // producing an invalid SELECT list.
        unreachable!(
            "ClusterId::push_select_columns is never called — \
             cluster_by_proximity emits its own SELECT via build_cluster_grouped_select"
        );
    }

    fn decode_tuple(row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error> {
        let id: Option<i32> = row.try_get::<_, Option<i32>>(0)?;
        Ok(ClusterId(id))
    }
}

// GeohashKey: column 0 is the `geohash` alias emitted by `ST_GeoHash(...)`,
// which the statement groups by its ordinal: `GROUP BY` binds a bare name
// to an input column before an output alias, so a table with its own
// `geohash` column would otherwise group by that column.
// Decode as `Option<String>` because `ST_GeoHash(NULL::geometry, _)` returns
// NULL — non-nullable geography columns never produce `None`; nullable
// (`Option<G>`) ones bucket NULLs into `GeohashKey(None)`.

impl sealed::Sealed for GeohashKey {}

impl IntoGroupKeyTuple for GeohashKey {
    fn __check_operands(
        &self,
        _scope: &crate::query::protected::OperandScope,
    ) -> Result<(), crate::query::ProtectedOperandError> {
        // The key is computed from the grouped query's spatial source
        // column, which the grouped terminal checks; it names no other
        // model column.
        Ok(())
    }

    type Decoded = GeohashKey;

    fn push_group_by_columns(&self, acc: &mut SqlAccumulator) {
        acc.push_sql("1");
    }

    fn push_select_columns(&self, _acc: &mut SqlAccumulator) {
        // Mirrors the `ClusterId` rationale: `bucket_by_cell` routes through
        // `build_geohash_grouped_select`, never the plain grouped path.
        unreachable!(
            "GeohashKey::push_select_columns is never called — \
             bucket_by_cell emits its own SELECT via build_geohash_grouped_select"
        );
    }

    fn decode_tuple(row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error> {
        let hash: Option<String> = row.try_get::<_, Option<String>>(0)?;
        Ok(GeohashKey(hash))
    }

    fn __computed_outputs(&self) -> &'static [&'static str] {
        &["geohash"]
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::ModelDescriptor;
    use crate::pg::accumulator::SqlAccumulator;
    use crate::query::grouped::IntoGroupKeyTuple;

    // ── Minimal Region stub ────────────────────────────────────────────────

    struct FakeRegion;
    impl crate::model::__sealed::Sealed for FakeRegion {}
    #[allow(clippy::manual_async_fn)]
    impl Model for FakeRegion {
        type Pk = i64;
        type Fields = ();
        fn table_name() -> &'static str {
            "regions"
        }
        fn pk_value(&self) -> &i64 {
            unreachable!()
        }
        fn descriptor() -> &'static ModelDescriptor {
            unreachable!()
        }
        fn get(
            _ctx: &mut crate::context::DjogiContext,
            _id: i64,
        ) -> impl std::future::Future<Output = Result<Self, crate::DjogiError>> + Send {
            async { unreachable!() }
        }
        fn create(
            _ctx: &mut crate::context::DjogiContext,
            _v: Self,
        ) -> impl std::future::Future<Output = Result<Self, crate::DjogiError>> + Send {
            async { unreachable!() }
        }
        fn save<'ctx>(
            &'ctx mut self,
            _ctx: &'ctx mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<(), crate::DjogiError>> + Send + 'ctx
        {
            async { unreachable!() }
        }
        fn delete(
            self,
            _ctx: &mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<(), crate::DjogiError>> + Send {
            async { unreachable!() }
        }
        fn refresh_from_db<'ctx>(
            &'ctx self,
            _ctx: &'ctx mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<Self, crate::DjogiError>> + Send + 'ctx
        {
            async { unreachable!() }
        }
    }

    // ── RegionKey implements IntoGroupKeyTuple ─────────────────────

    #[test]
    fn region_key_implements_into_group_key_tuple() {
        fn assert_bound<T: IntoGroupKeyTuple>() {}
        assert_bound::<RegionKey<FakeRegion>>();
    }

    // ── push_select_columns emits `r.<pk-col> AS rk0` ─────────────

    #[test]
    fn push_select_columns_emits_qualified_alias() {
        let key = RegionKey::<FakeRegion> {
            region_pk: None,
            r_pk_col: Some("id"),
            _phantom: PhantomData,
        };
        let mut acc = SqlAccumulator::new("");
        key.push_select_columns(&mut acc);
        assert_eq!(acc.sql(), "r.id AS rk0");
    }

    // ── push_group_by_columns emits `r.<pk-col>` ──────────────────

    #[test]
    fn push_group_by_columns_emits_qualified_column() {
        let key = RegionKey::<FakeRegion> {
            region_pk: None,
            r_pk_col: Some("id"),
            _phantom: PhantomData,
        };
        let mut acc = SqlAccumulator::new("");
        key.push_group_by_columns(&mut acc);
        assert_eq!(acc.sql(), "r.id");
    }

    // ── SpatialJoinSpec fields are accessible (crate-internal) ─────

    #[test]
    fn spatial_join_spec_fields_are_readable() {
        let spec = SpatialJoinSpec {
            t_geo_col: "location",
            regions: RegionRows::of(QuerySet::<FakeRegion>::new()),
            r_geo_col: "boundary",
            r_pk_col: "id",
            r_storage: crate::storage_identity::TableStorage::new("Region", "regions", &[]),
        };
        assert_eq!(spec.t_geo_col, "location");
        assert_eq!(spec.r_geo_col, "boundary");
        assert_eq!(spec.r_pk_col, "id");
    }

    // ── ClusterRadius constructors ───────────────────────────────────

    #[test]
    fn cluster_radius_meters_converts_to_degrees() {
        let r = ClusterRadius::meters(500.0);
        let expected = 500.0_f64 / 111_320.0;
        let diff = (r.eps_degrees - expected).abs();
        assert!(
            diff < 1e-12,
            "eps_degrees should be 500/111320, got {}",
            r.eps_degrees
        );
        assert_eq!(r.minpoints, 1, "default min_points should be 1");
    }

    #[test]
    fn cluster_radius_min_points_builder() {
        let r = ClusterRadius::meters(500.0).min_points(3);
        assert_eq!(r.minpoints, 3);
    }

    #[test]
    fn cluster_radius_degrees_constructor() {
        let r = ClusterRadius::degrees(0.01);
        let diff = (r.eps_degrees - 0.01_f64).abs();
        assert!(
            diff < 1e-12,
            "expected eps_degrees = 0.01, got {}",
            r.eps_degrees
        );
        assert_eq!(r.minpoints, 1);
    }

    // ── GeohashPrecision::as_i32 ─────────────────────────────────────

    #[test]
    fn geohash_precision_as_i32_returns_correct_value() {
        assert_eq!(GeohashPrecision::P1.as_i32(), 1);
        assert_eq!(GeohashPrecision::P5.as_i32(), 5);
        assert_eq!(GeohashPrecision::P12.as_i32(), 12);
    }

    // ── ClusterId IntoGroupKeyTuple ──────────────────────────────────

    #[test]
    fn cluster_id_implements_into_group_key_tuple() {
        fn assert_bound<T: IntoGroupKeyTuple>() {}
        assert_bound::<ClusterId>();
    }

    /// `ClusterId::push_select_columns` is a load-bearing `unreachable!`:
    /// `cluster_by_proximity` always routes through `build_cluster_grouped_select`,
    /// which emits its own SELECT expression. This test asserts the panic
    /// fires so a future refactor that accidentally hits the plain grouped
    /// path cannot silently emit an invalid bare alias.
    #[test]
    #[should_panic(expected = "ClusterId::push_select_columns is never called")]
    fn cluster_id_push_select_panics_because_unreachable() {
        let key = ClusterId(None);
        let mut acc = SqlAccumulator::new("");
        key.push_select_columns(&mut acc);
    }

    #[test]
    fn cluster_id_push_group_by_emits_alias() {
        let key = ClusterId(None);
        let mut acc = SqlAccumulator::new("");
        key.push_group_by_columns(&mut acc);
        assert_eq!(acc.sql(), "cluster_id");
    }

    // ── GeohashKey IntoGroupKeyTuple ─────────────────────────────────

    #[test]
    fn geohash_key_implements_into_group_key_tuple() {
        fn assert_bound<T: IntoGroupKeyTuple>() {}
        assert_bound::<GeohashKey>();
    }

    /// `GeohashKey::push_select_columns` is a load-bearing `unreachable!`:
    /// `bucket_by_cell` always routes through `build_geohash_grouped_select`,
    /// which emits its own SELECT expression. This test asserts the panic
    /// fires so a future refactor that accidentally hits the plain grouped
    /// path cannot silently emit an invalid bare alias.
    #[test]
    #[should_panic(expected = "GeohashKey::push_select_columns is never called")]
    fn geohash_key_push_select_panics_because_unreachable() {
        let key = GeohashKey(None);
        let mut acc = SqlAccumulator::new("");
        key.push_select_columns(&mut acc);
    }

    #[test]
    fn geohash_key_groups_by_its_output_ordinal() {
        // The cell is the first output column; a bare `geohash` would name
        // an input column of that name first.
        let key = GeohashKey(None);
        let mut acc = SqlAccumulator::new("");
        key.push_group_by_columns(&mut acc);
        assert_eq!(acc.sql(), "1");
    }
}
