//! Filters that name a column of another relation in the same statement.
//!
//! A filter rendered into a statement with more than one relation can name a
//! column the queried model does not declare: the outer relation of a
//! lateral join, the other side of a pair join, a child joined by
//! `select_related`, or the query enclosing a correlated subquery. A bare
//! `OuterRef::as_expr()` reaches it, and PostgreSQL resolves the name to the
//! relation in scope that declares it.
//!
//! These statements run over models with no field encrypted at rest. The
//! validation that guards columns encrypted at rest classifies every
//! reference against the relations its statement actually contains — when
//! the terminal checks the operation and again when the filter is rendered —
//! so each statement here runs and returns the rows PostgreSQL's resolution
//! implies.
//!
//! The seed: three auctions with a `reserve` only `Auction` declares, bids
//! with an `amount` only `Bid` declares, and one watcher whose `budget` only
//! `Watcher` declares.

use djogi::prelude::*;

#[model(table = "xrel_auctions", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct Auction {
    pub title: String,
    pub reserve: i64,
}

#[model(table = "xrel_bids", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Bid {
    pub auction_id: ForeignKey<Auction>,
    pub amount: i64,
}

/// A proxy over `Bid`'s table: it reads the same rows.
#[model(table = "xrel_bids", pk = HeerId, no_default, proxy_for = Bid)]
#[derive(Debug, Clone)]
pub struct BidView {
    pub auction_id: ForeignKey<Auction>,
    pub amount: i64,
}

#[model(table = "xrel_watchers", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct Watcher {
    pub budget: i64,
}

struct Seed {
    lamp: Auction,
    chair: Auction,
    desk: Auction,
}

/// `lamp` (reserve 100) takes bids of 50 and 150; `chair` (reserve 300)
/// takes 200, 350 and 400; `desk` (reserve 1000) takes 10. One watcher has
/// a budget of 250, which covers only the lamp's reserve.
async fn seed(ctx: &mut DjogiContext) -> Seed {
    let mut auction = async |title: &str, reserve: i64| {
        Auction::create(
            ctx,
            Auction {
                title: title.to_string(),
                reserve,
                ..Default::default()
            },
        )
        .await
        .expect("create auction")
    };
    let lamp = auction("lamp", 100).await;
    let chair = auction("chair", 300).await;
    let desk = auction("desk", 1000).await;
    for (on, amount) in [
        (&lamp, 50),
        (&lamp, 150),
        (&chair, 200),
        (&chair, 350),
        (&chair, 400),
        (&desk, 10),
    ] {
        Bid::create(
            ctx,
            Bid {
                id: <HeerId as djogi::PrimaryKey>::sentinel(),
                created_at: djogi::types::DateTime::UNIX_EPOCH,
                updated_at: djogi::types::DateTime::UNIX_EPOCH,
                auction_id: ForeignKey::new(on.id),
                amount,
            },
        )
        .await
        .expect("create bid");
    }
    Watcher::create(
        ctx,
        Watcher {
            budget: 250,
            ..Default::default()
        },
    )
    .await
    .expect("create watcher");
    Seed { lamp, chair, desk }
}

/// `(title, amount)` pairs, sorted.
fn titled(pairs: impl IntoIterator<Item = (String, i64)>) -> Vec<(String, i64)> {
    let mut pairs: Vec<_> = pairs.into_iter().collect();
    pairs.sort();
    pairs
}

fn pairs_of(expected: &[(&str, i64)]) -> Vec<(String, i64)> {
    titled(
        expected
            .iter()
            .map(|(title, amount)| (title.to_string(), *amount)),
    )
}

/// The bids of the outer auction whose amount reaches that auction's
/// reserve: `amount >= reserve`, where `reserve` is a bare name only the
/// lateral outer relation declares.
fn bids_meeting_the_outer_reserve() -> QuerySet<Bid> {
    Bid::objects()
        .filter_expr(|f| {
            f.auction_id()
                .as_pk_expr()
                .eq(AuctionOuterRef::id().as_lateral_outer_expr())
        })
        .filter_expr(|f| {
            f.amount()
                .as_expr()
                .gte(AuctionOuterRef::reserve().as_expr())
        })
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn lateral_inner_filter_compares_with_an_outer_only_column(mut ctx: DjogiContext) {
    let seed = seed(&mut ctx).await;

    let pairs = Auction::objects()
        .join_lateral(bids_meeting_the_outer_reserve())
        .fetch_all(&mut ctx)
        .await
        .expect("a lateral filter may name a column of the outer relation");
    assert_eq!(
        titled(pairs.into_iter().map(|(a, b)| (a.title, b.amount))),
        pairs_of(&[("chair", 350), ("chair", 400), ("lamp", 150)]),
    );

    let count = Auction::objects()
        .join_lateral(bids_meeting_the_outer_reserve())
        .count(&mut ctx)
        .await
        .expect("lateral count");
    assert_eq!(count, 3);

    let first = Auction::objects()
        .filter(|f| f.title().eq("lamp".to_string()))
        .join_lateral(bids_meeting_the_outer_reserve())
        .first(&mut ctx)
        .await
        .expect("lateral first")
        .expect("the lamp has a bid over its reserve");
    assert_eq!((first.0.id, first.1.amount), (seed.lamp.id, 150));

    // The left lateral keeps the desk, whose only bid misses its reserve.
    let left = Auction::objects()
        .left_join_lateral(bids_meeting_the_outer_reserve())
        .fetch_all(&mut ctx)
        .await
        .expect("left lateral");
    let mut unmatched: Vec<_> = left
        .iter()
        .filter(|(_, bid)| bid.is_none())
        .map(|(auction, _)| auction.id)
        .collect();
    unmatched.sort();
    assert_eq!(unmatched, vec![seed.desk.id]);
    assert_eq!(left.len(), 4, "three matched bids plus the unmatched desk");
    let left_count = Auction::objects()
        .left_join_lateral(bids_meeting_the_outer_reserve())
        .count(&mut ctx)
        .await
        .expect("left lateral count");
    assert_eq!(left_count, 4);
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn lateral_inner_subquery_reaches_the_outer_relation(mut ctx: DjogiContext) {
    let seed = seed(&mut ctx).await;

    // `EXISTS (SELECT 1 FROM xrel_watchers WHERE budget >= reserve)`: the
    // subquery inside the lateral filter names `reserve`, which neither the
    // watchers nor the bids declare, so it resolves to the outer auction.
    let inner = Bid::objects()
        .filter_expr(|f| {
            f.auction_id()
                .as_pk_expr()
                .eq(AuctionOuterRef::id().as_lateral_outer_expr())
        })
        .filter_expr(|_| {
            Exists::new(Watcher::objects().filter_expr(|w| {
                w.budget()
                    .as_expr()
                    .gte(AuctionOuterRef::reserve().as_expr())
            }))
            .as_expr()
        });
    let pairs = Auction::objects()
        .join_lateral(inner)
        .fetch_all(&mut ctx)
        .await
        .expect("a subquery in a lateral filter may name the outer relation's column");
    assert!(pairs.iter().all(|(auction, _)| auction.id == seed.lamp.id));
    assert_eq!(
        titled(pairs.into_iter().map(|(a, b)| (a.title, b.amount))),
        pairs_of(&[("lamp", 50), ("lamp", 150)]),
        "only the lamp's reserve is within the watcher's budget",
    );
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn lateral_proxy_inner_compares_with_an_outer_only_column(mut ctx: DjogiContext) {
    seed(&mut ctx).await;

    let inner = BidView::objects()
        .filter_expr(|f| {
            f.auction_id()
                .as_pk_expr()
                .eq(AuctionOuterRef::id().as_lateral_outer_expr())
        })
        .filter_expr(|f| {
            f.amount()
                .as_expr()
                .gte(AuctionOuterRef::reserve().as_expr())
        });
    let pairs = Auction::objects()
        .join_lateral(inner)
        .fetch_all(&mut ctx)
        .await
        .expect("a proxy's lateral filter may name a column of the outer relation");
    assert_eq!(
        titled(pairs.into_iter().map(|(a, b)| (a.title, b.amount))),
        pairs_of(&[("chair", 350), ("chair", 400), ("lamp", 150)]),
    );
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn pair_side_filters_compare_with_the_other_side(mut ctx: DjogiContext) {
    seed(&mut ctx).await;

    // Every (bid, auction) pair whose bid reaches the auction's reserve:
    // `r.reserve <= amount`, where `amount` is a bare name only the left
    // side declares.
    let expected = pairs_of(&[
        ("chair", 350),
        ("chair", 400),
        ("lamp", 150),
        ("lamp", 200),
        ("lamp", 350),
        ("lamp", 400),
    ]);
    let right_side = Bid::objects()
        .cross_join_with(Auction::objects())
        .filter_right(|f| f.reserve().as_expr().lte(BidOuterRef::amount().as_expr()))
        .fetch_all(&mut ctx)
        .await
        .expect("a right-side filter may name a column only the left side declares");
    assert_eq!(
        titled(right_side.into_iter().map(|(b, a)| (a.title, b.amount))),
        expected,
    );

    // The same pairs from the left: `l.amount >= reserve`.
    let left_side = Bid::objects()
        .cross_join_with(Auction::objects())
        .filter_left(|f| {
            f.amount()
                .as_expr()
                .gte(AuctionOuterRef::reserve().as_expr())
        });
    let count = left_side.clone().count(&mut ctx).await.expect("pair count");
    assert_eq!(count, 6);
    let left_side = left_side
        .fetch_all(&mut ctx)
        .await
        .expect("a left-side filter may name a column only the right side declares");
    assert_eq!(
        titled(left_side.into_iter().map(|(b, a)| (a.title, b.amount))),
        expected,
    );
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn select_related_filter_compares_with_a_joined_child(mut ctx: DjogiContext) {
    seed(&mut ctx).await;

    // `amount >= reserve`, where `reserve` is a bare name only the joined
    // auction declares.
    let rows = Bid::objects()
        .select_related(BidRelated::auction())
        .filter_expr(|f| {
            f.amount()
                .as_expr()
                .gte(AuctionOuterRef::reserve().as_expr())
        })
        .fetch_all_joined(&mut ctx)
        .await
        .expect("a select_related filter may name a column of the joined child");
    let pairs = rows.iter().map(|row| {
        let auction = row
            .get(BidRelated::auction())
            .expect("every bid's auction is joined");
        (auction.title.clone(), row.row.amount)
    });
    assert_eq!(
        titled(pairs),
        pairs_of(&[("chair", 350), ("chair", 400), ("lamp", 150)]),
    );
}

/// Auctions with a bid of their own that reaches their reserve, through a
/// correlated subquery: the bid is matched to the auction by the qualified
/// outer key, and its amount is compared with the bare outer `reserve`.
fn auctions_with_a_qualifying_bid() -> QuerySet<Auction> {
    Auction::objects().filter_expr(|_| {
        Exists::new(
            Bid::objects()
                .filter_expr(|f| {
                    f.auction_id()
                        .as_pk_expr()
                        .eq(AuctionOuterRef::id().as_qualified_expr())
                })
                .filter_expr(|f| {
                    f.amount()
                        .as_expr()
                        .gte(AuctionOuterRef::reserve().as_expr())
                }),
        )
        .as_expr()
    })
}

/// `EXISTS (SELECT 1 FROM xrel_bids WHERE amount >= reserve)`: some bid, on
/// any auction, reaches the enclosing row's reserve. Only the bare outer
/// `reserve` correlates it, so it holds wherever the enclosing relation
/// exposes the auction's columns, under whatever name the statement gives
/// that relation.
fn some_bid_reaches_the_reserve() -> Expr<bool> {
    Exists::new(Bid::objects().filter_expr(|f| {
        f.amount()
            .as_expr()
            .gte(AuctionOuterRef::reserve().as_expr())
    }))
    .as_expr()
}

fn titles(auctions: Vec<Auction>) -> Vec<String> {
    let mut titles: Vec<String> = auctions.into_iter().map(|a| a.title).collect();
    titles.sort();
    titles
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn correlated_subquery_compares_with_an_outer_only_column(mut ctx: DjogiContext) {
    seed(&mut ctx).await;

    let auctions = auctions_with_a_qualifying_bid()
        .fetch_all(&mut ctx)
        .await
        .expect("a correlated subquery may name the enclosing model's column");
    assert_eq!(titles(auctions), vec!["chair", "lamp"]);
    let count = auctions_with_a_qualifying_bid()
        .count(&mut ctx)
        .await
        .expect("correlated count");
    assert_eq!(count, 2);
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn set_operation_arm_subquery_compares_with_its_outer_column(mut ctx: DjogiContext) {
    seed(&mut ctx).await;

    let auctions = auctions_with_a_qualifying_bid()
        .union(Auction::objects().filter(|f| f.title().eq("desk".to_string())))
        .fetch_all(&mut ctx)
        .await
        .expect("a set-operation arm's subquery may name its model's column");
    assert_eq!(titles(auctions), vec!["chair", "desk", "lamp"]);
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn cte_consumer_subquery_compares_with_its_outer_column(mut ctx: DjogiContext) {
    seed(&mut ctx).await;

    // `SELECT ... FROM open_auctions WHERE EXISTS (SELECT 1 FROM xrel_bids
    // WHERE amount >= reserve)`: `reserve` resolves to the CTE the consumer
    // reads, which projects the auction's columns.
    let auctions = Auction::objects()
        .with("open_auctions", Auction::objects())
        .expect("with")
        .from_cte("open_auctions")
        .expect("from_cte")
        .filter(|_| some_bid_reaches_the_reserve())
        .fetch_all(&mut ctx)
        .await
        .expect("a CTE consumer's subquery may name the CTE's column");
    assert_eq!(
        titles(auctions),
        vec!["chair", "lamp"],
        "some bid reaches the lamp's and the chair's reserve, none the desk's",
    );
}

#[djogi::djogi_test(sync_models = [Auction, Bid, Watcher])]
async fn values_join_filter_subquery_compares_with_its_outer_column(mut ctx: DjogiContext) {
    let seed = seed(&mut ctx).await;

    let ranks: InlineValues<(HeerId, i64)> = InlineValues::new(
        vec![(seed.lamp.id, 1), (seed.chair.id, 2), (seed.desk.id, 3)],
        "ranked",
        ("auction_id", "rank"),
    )
    .expect("valid InlineValues");
    // The joined model is aliased in the statement, so the subquery reaches
    // its columns by bare name only: `reserve` resolves to the model, the
    // one relation of the join that declares it.
    let pairs = Auction::objects()
        .filter_expr(|_| some_bid_reaches_the_reserve())
        .join_values(ranks, |a, v| a.id().eq_values(v.col0()))
        .fetch_all(&mut ctx)
        .await
        .expect("a VALUES join's filter subquery may name the model's column");
    let mut ranked: Vec<(i64, String)> = pairs
        .into_iter()
        .map(|(auction, (_, rank))| (rank, auction.title))
        .collect();
    ranked.sort();
    assert_eq!(
        ranked,
        vec![(1, "lamp".to_string()), (2, "chair".to_string())]
    );
}
