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

#[model(table = "vsq_corr_contributors", no_default)]
#[derive(Debug, Clone)]
pub struct Contributor {
    pub author_id: ForeignKey<Author>,
}

// Both scopes contain author_id. A bare inner reference would compare
// the post to itself and return both contributors.
#[djogi::djogi_test(sync_models = [Author, Post, Contributor])]
async fn correlate_outer_relation_to_inner_scalar_key(mut ctx: DjogiContext) {
    let published = Author::create(&mut ctx, mk_author("published"))
        .await
        .unwrap();
    let silent = Author::create(&mut ctx, mk_author("silent")).await.unwrap();
    for author in [published.id, silent.id] {
        Contributor::create(
            &mut ctx,
            Contributor {
                id: <HeerIdRecencyBiased as PrimaryKey>::sentinel(),
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                updated_at: time::OffsetDateTime::UNIX_EPOCH,
                author_id: ForeignKey::new(author),
            },
        )
        .await
        .unwrap();
    }
    Post::create(&mut ctx, mk_post(published.id, true))
        .await
        .unwrap();
    let selected = Contributor::objects()
        .filter_expr(|_| {
            Exists::new(Post::objects().filter_expr(|p| {
                p.author_id()
                    .as_expr()
                    .eq(ContributorOuterRef::author_id().as_qualified_pk_expr())
            }))
            .as_expr()
        })
        .group_by(|c| c.author_id())
        .annotate(|c| c.id().count())
        .fetch_all(&mut ctx)
        .await
        .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].0.key(), published.id);
    let silent_only = Contributor::objects()
        .filter(|_| {
            Exists::new(
                Author::objects()
                    .filter(|a| a.name().eq("silent".to_owned()))
                    .filter_expr(|a| {
                        a.id()
                            .as_expr()
                            .eq(ContributorOuterRef::author_id().as_qualified_pk_expr())
                    }),
            )
            .as_expr()
        })
        .fetch_all(&mut ctx)
        .await
        .unwrap();
    assert_eq!(silent_only.len(), 1);
    assert_eq!(silent_only[0].author_id.key(), silent.id);
}
