use djogi::prelude::*;

#[model(table = "vsq_corr_authors")]
#[derive(Debug, Clone)]
pub struct Author {
    #[field(expose(public))]
    pub name: String,
}

#[model(table = "vsq_corr_posts")]
#[derive(Debug, Clone)]
pub struct Post {
    #[field(expose(public))]
    pub author_id: HeerIdRecencyBiased,
    #[field(expose(public))]
    pub published: bool,
}

fn mk_author(name: &str) -> Author {
    Author {
        id: <HeerIdRecencyBiased as PrimaryKey>::sentinel(),
        created_at: time::OffsetDateTime::now_utc(),
        updated_at: time::OffsetDateTime::now_utc(),
        name: name.to_string(),
    }
}

fn mk_post(author_id: HeerIdRecencyBiased, published: bool) -> Post {
    Post {
        id: <HeerIdRecencyBiased as PrimaryKey>::sentinel(),
        created_at: time::OffsetDateTime::now_utc(),
        updated_at: time::OffsetDateTime::now_utc(),
        author_id,
        published,
    }
}

#[djogi::djogi_test(sync_models = [Author, Post])]
async fn correlated_exists_returns_authors_with_published_posts(mut ctx: DjogiContext) {
    let a1 = Author::create(&mut ctx, mk_author("a1"))
        .await
        .expect("create a1");
    let a2 = Author::create(&mut ctx, mk_author("a2"))
        .await
        .expect("create a2");

    Post::create(&mut ctx, mk_post(a1.id, true))
        .await
        .expect("create published post");
    Post::create(&mut ctx, mk_post(a2.id, false))
        .await
        .expect("create unpublished post");

    let has_published = VisageExists::new(PostPublic::filter(|p| {
        Q::Expression(p.published().as_expr().eq(Expr::literal(true)))
            & Q::Expression(
                p.author_id()
                    .as_expr()
                    .eq(AuthorOuterRef::id().as_qualified_expr()),
            )
    }))
    .expect("no subquery modifiers");
    let rows = Author::objects()
        .filter(|_| has_published.clone())
        .fetch_all(&mut ctx)
        .await
        .expect("fetch correlated EXISTS rows");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, a1.id);
    assert_eq!(rows[0].name, "a1");
}

/// Grouping must keep the outer table visible to a qualified reference.
/// Every inner row also has an id, so losing the qualifier can silently
/// change the predicate even when PostgreSQL accepts the statement.
#[djogi::djogi_test(sync_models = [Author, Post])]
async fn grouped_membership_preserves_qualified_outer_id(mut ctx: DjogiContext) {
    let published = Author::create(&mut ctx, mk_author("published"))
        .await
        .unwrap();
    let draft = Author::create(&mut ctx, mk_author("draft")).await.unwrap();
    let silent = Author::create(&mut ctx, mk_author("silent")).await.unwrap();
    for (author, visible) in [
        (published.id, true),
        (published.id, true),
        (draft.id, false),
    ] {
        let post = Post::create(&mut ctx, mk_post(author, visible))
            .await
            .unwrap();
        assert_ne!(post.id, author);
    }
    let matching = || {
        Exists::new(
            Post::objects()
                .filter(|p| p.published().eq(true))
                .filter_expr(|p| {
                    p.author_id()
                        .as_expr()
                        .eq(AuthorOuterRef::id().as_qualified_expr())
                }),
        )
        .as_expr()
    };
    let eligible = Author::objects()
        .filter(|a| a.name().neq("ignored".to_owned()))
        .filter_expr(|_| matching())
        .group_by(|a| (a.id(), a.name()))
        .annotate(|a| a.id().count())
        .order_by(|(_, name), _| name.asc())
        .limit(2)
        .fetch_all(&mut ctx)
        .await
        .expect("grouped correlated EXISTS");
    assert_eq!(eligible, vec![((published.id, published.name), 1)]);
    let absent = Author::objects()
        .exclude(|_| matching())
        .group_by(|a| a.name())
        .annotate(|a| a.id().count())
        .order_by(|name, _| name.asc())
        .limit(2)
        .fetch_all(&mut ctx)
        .await
        .expect("grouped correlated NOT EXISTS");
    assert_eq!(absent, vec![(draft.name, 1), (silent.name, 1)]);
}
