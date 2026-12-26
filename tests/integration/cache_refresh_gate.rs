// Integration coverage for the portable cache/refresh gate.
//
// These tests pin the boundary introduced after the raw-Sassi ingress removal:
// cache and refresh may only accept querysets whose complete Q<T> tree reduces
// to Djogi-provenanced portable predicates. Ordinary PostgreSQL queries remain
// valid, but SQL-only predicates must not enter Punnu-backed cache state.

use djogi::prelude::*;
use djogi::query::PortablePredicateError;

#[model(table = "cache_refresh_rows", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct CacheRefreshGateRow {
    pub label: String,
    pub active: bool,
    pub ratings: Vec<i32>,
}

fn assert_cache_invalid_condition(err: PortablePredicateError) {
    assert!(
        matches!(err, PortablePredicateError::CacheInvalidNode { kind } if kind == "Condition"),
        "expected SQL-only Condition to be rejected at portable boundary; got {err:?}",
    );
}

#[djogi::djogi_test(sync_models = [CacheRefreshGateRow])]
async fn cache_rejects_pg_specific_predicate(mut ctx: djogi::DjogiContext) {
    let punnu = ctx
        .punnu::<CacheRefreshGateRow>()
        .expect("punnu registered for CacheRefreshGateRow");

    let result = CacheRefreshGateRow::objects()
        .filter(|f| f.label().explicit_pg_predicate().contains("alpha"))
        .cache(&punnu);

    let err = match result {
        Ok(_) => panic!("cache gate must reject SQL-only PostgreSQL predicate"),
        Err((_queryset, err)) => err,
    };
    assert_cache_invalid_condition(err);

    let rows = CacheRefreshGateRow::objects()
        .none()
        .cache(&punnu)
        .expect("none() must satisfy the portable false cache gate")
        .fetch_all(&mut ctx)
        .await
        .expect("empty cache-bound queryset should fetch successfully");

    assert!(
        rows.is_empty(),
        "none().cache(...).fetch_all() must return no rows"
    );
    assert_eq!(
        punnu.len(),
        0,
        "none().cache(...) must not insert rows into the Punnu",
    );
}

#[djogi::djogi_test(sync_models = [CacheRefreshGateRow])]
async fn refresh_rejects_pg_specific_predicate(mut ctx: djogi::DjogiContext) {
    let pool = ctx
        .share_pool()
        .expect("djogi_test context must have a pool");
    let punnu = ctx
        .punnu::<CacheRefreshGateRow>()
        .expect("punnu registered for CacheRefreshGateRow");
    let auth =
        djogi::auth::AuthContext::new(djogi::HeerId::from_i64(1).expect("HeerId(1) is valid"));

    let result = CacheRefreshGateRow::objects()
        .filter(|f| f.label().explicit_pg_predicate().contains("alpha"))
        .refresh_into(&punnu, pool, auth);

    let err = match result {
        Ok(_) => panic!("refresh gate must reject SQL-only PostgreSQL predicate"),
        Err((_queryset, err)) => err,
    };
    assert_cache_invalid_condition(err);

    let _ = &mut ctx;
}

#[djogi::djogi_test(sync_models = [CacheRefreshGateRow])]
async fn array_root_field_equality_and_membership_are_portable(mut ctx: djogi::DjogiContext) {
    CacheRefreshGateRow::create(
        &mut ctx,
        CacheRefreshGateRow {
            label: "matching-array".into(),
            active: true,
            ratings: vec![1, 2, 3],
            ..Default::default()
        },
    )
    .await
    .expect("create matching array row");

    CacheRefreshGateRow::create(
        &mut ctx,
        CacheRefreshGateRow {
            label: "different-order-array".into(),
            active: true,
            ratings: vec![3, 2, 1],
            ..Default::default()
        },
    )
    .await
    .expect("create different array row");

    let eq_rows = CacheRefreshGateRow::objects()
        .filter(|f| f.ratings().eq(vec![1, 2, 3]))
        .fetch_all(&mut ctx)
        .await
        .expect("portable array equality must emit SQL");
    assert_eq!(eq_rows.len(), 1);
    assert_eq!(eq_rows[0].label, "matching-array");

    let in_rows = CacheRefreshGateRow::objects()
        .filter(|f| f.ratings().in_([vec![1, 2, 3]]))
        .fetch_all(&mut ctx)
        .await
        .expect("portable array membership must emit SQL");
    assert_eq!(in_rows.len(), 1);
    assert_eq!(in_rows[0].label, "matching-array");

    let pool = ctx
        .share_pool()
        .expect("djogi_test context must have a pool");
    let punnu = ctx
        .punnu::<CacheRefreshGateRow>()
        .expect("punnu registered for CacheRefreshGateRow");
    let auth =
        djogi::auth::AuthContext::new(djogi::HeerId::from_i64(1).expect("HeerId(1) is valid"));

    CacheRefreshGateRow::objects()
        .filter(|f| f.ratings().eq(vec![1, 2, 3]))
        .cache(&punnu)
        .expect("cache gate must accept portable array equality");

    CacheRefreshGateRow::objects()
        .filter(|f| f.ratings().eq(vec![1, 2, 3]))
        .refresh_into(&punnu, pool, auth)
        .expect("refresh gate must accept portable array equality");

    let _ = &mut ctx;
}

#[djogi::djogi_test(sync_models = [CacheRefreshGateRow])]
async fn refresh_none_remains_empty_across_delta_ticks(mut ctx: djogi::DjogiContext) {
    CacheRefreshGateRow::create(
        &mut ctx,
        CacheRefreshGateRow {
            label: "initial".into(),
            active: true,
            ..Default::default()
        },
    )
    .await
    .expect("create initial row");

    let pool = ctx
        .share_pool()
        .expect("djogi_test context must have a pool");
    let punnu = ctx
        .punnu::<CacheRefreshGateRow>()
        .expect("punnu registered for CacheRefreshGateRow");
    let auth =
        djogi::auth::AuthContext::new(djogi::HeerId::from_i64(1).expect("HeerId(1) is valid"));

    let handle = CacheRefreshGateRow::objects()
        .none()
        .refresh_into(&punnu, pool, auth)
        .expect("none() must satisfy the portable false refresh gate");

    let tick_1 = handle
        .update()
        .await
        .expect("empty refresh first tick must succeed");
    assert_eq!(
        tick_1.applied, 0,
        "none().refresh_into(...).update() must not apply source rows",
    );
    assert_eq!(
        punnu.len(),
        0,
        "none().refresh_into(...) must not insert rows into the Punnu",
    );

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let later = CacheRefreshGateRow::create(
        &mut ctx,
        CacheRefreshGateRow {
            label: "later".into(),
            active: true,
            ..Default::default()
        },
    )
    .await
    .expect("create later row");

    let tick_2 = handle
        .update()
        .await
        .expect("empty refresh delta tick must succeed");
    assert_eq!(
        tick_2.applied, 0,
        "none().refresh_into(...) must remain empty after later source changes",
    );
    assert!(
        punnu.get(&later.id).is_none(),
        "delta ticks from a none() refresh must not leak later source rows into Punnu",
    );
    assert_eq!(
        punnu.len(),
        0,
        "empty refresh subscription must leave the Punnu empty across ticks",
    );
}

#[djogi::djogi_test(sync_models = [CacheRefreshGateRow])]
async fn refresh_full_tick_pushes_portable_filter_and_source_watermark(
    mut ctx: djogi::DjogiContext,
) {
    let visible = CacheRefreshGateRow::create(
        &mut ctx,
        CacheRefreshGateRow {
            label: "visible".into(),
            active: true,
            ..Default::default()
        },
    )
    .await
    .expect("create visible row");

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let hidden = CacheRefreshGateRow::create(
        &mut ctx,
        CacheRefreshGateRow {
            label: "hidden".into(),
            active: false,
            ..Default::default()
        },
    )
    .await
    .expect("create hidden row");

    assert!(
        hidden.updated_at >= visible.updated_at,
        "fixture must give the hidden row the table high watermark",
    );

    let pool = ctx
        .share_pool()
        .expect("djogi_test context must have a pool");
    let punnu = ctx
        .punnu::<CacheRefreshGateRow>()
        .expect("punnu registered for CacheRefreshGateRow");
    let auth =
        djogi::auth::AuthContext::new(djogi::HeerId::from_i64(1).expect("HeerId(1) is valid"));

    let handle = CacheRefreshGateRow::objects()
        .filter(|f| f.active().eq(true))
        .refresh_into(&punnu, pool, auth)
        .expect("portable bool predicate must satisfy refresh gate");

    let tick = handle
        .update()
        .await
        .expect("filtered refresh tick must succeed");

    assert_eq!(
        tick.applied, 1,
        "full baseline tick must push active=true into SQL and apply only the visible row",
    );
    assert!(
        punnu.get(&visible.id).is_some(),
        "matching row must be inserted into Punnu",
    );
    assert!(
        punnu.get(&hidden.id).is_none(),
        "non-matching row must not be inserted during the filtered full baseline tick",
    );
    assert_eq!(
        handle.watermark(),
        Some(hidden.updated_at),
        "refresh must advance to the unfiltered table high watermark, not just the max matching row",
    );
}

/// Points at [`CacheRefreshGateRow`], for the relation loaders.
#[model(table = "cache_refresh_children", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct CacheRefreshGateChild {
    pub parent_id: ForeignKey<CacheRefreshGateRow>,
}

/// A subscription follows every row the filter accepts, so a queryset that
/// narrows them further is handed back instead of being followed in full.
#[djogi::djogi_test(sync_models = [CacheRefreshGateRow])]
async fn refresh_rejects_modifiers_it_cannot_apply(mut ctx: djogi::DjogiContext) {
    let pool = ctx
        .share_pool()
        .expect("djogi_test context must have a pool");
    let punnu = ctx
        .punnu::<CacheRefreshGateRow>()
        .expect("punnu registered for CacheRefreshGateRow");
    let auth =
        djogi::auth::AuthContext::new(djogi::HeerId::from_i64(1).expect("HeerId(1) is valid"));

    let all = CacheRefreshGateRow::objects;
    for (queryset, modifier) in [
        (all().limit(1), "limit"),
        (all().offset(1), "offset"),
        (all().distinct(), "distinct"),
        (all().distinct_on(|f| f.label()), "distinct"),
        (all().select_for_update(), "row locks"),
    ] {
        match queryset.refresh_into(&punnu, pool.clone(), auth.clone()) {
            Err((
                _queryset,
                djogi::query::PortablePredicateError::UnsupportedRefreshModifiers { modifiers },
            )) => assert_eq!(modifiers, vec![modifier]),
            Err((_queryset, other)) => panic!("{modifier}: unexpected error {other:?}"),
            Ok(_) => panic!("{modifier}: refresh_into must refuse the queryset"),
        }
    }

    let children = ctx
        .punnu::<CacheRefreshGateChild>()
        .expect("punnu registered for CacheRefreshGateChild");
    let child = CacheRefreshGateChild::objects;
    for (queryset, modifier) in [
        (
            child().prefetch(CacheRefreshGateChildRelated::parent()),
            "prefetch",
        ),
        (
            child().select_related(CacheRefreshGateChildRelated::parent()),
            "select_related",
        ),
    ] {
        match queryset.refresh_into(&children, pool.clone(), auth.clone()) {
            Err((
                _queryset,
                djogi::query::PortablePredicateError::UnsupportedRefreshModifiers { modifiers },
            )) => assert_eq!(modifiers, vec![modifier]),
            Err((_queryset, other)) => panic!("{modifier}: unexpected error {other:?}"),
            Ok(_) => panic!("{modifier}: refresh_into must refuse the queryset"),
        }
    }

    let portable = CacheRefreshGateRow::objects()
        .limit(1)
        .try_portable()
        .unwrap_or_else(|(_queryset, err)| panic!("an unfiltered queryset is portable: {err}"));
    assert!(
        portable.refresh_into(&punnu, pool, auth).is_err(),
        "PortableQuerySet::refresh_into must refuse the queryset too"
    );
    let _ = &mut ctx;
}
