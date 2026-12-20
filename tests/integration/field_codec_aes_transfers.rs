// Columns encrypted at rest never move through SQL.
//
// # What this file pins
//
// An encrypted column stores ciphertext authenticated under its storage
// owner's identity. SQL that writes, copies, compares or exports the column
// without the field codec would store plaintext where ciphertext belongs,
// expose ciphertext as ordinary bytes, or move it to a column that
// authenticates under another identity. Each statement below is built
// outside the restricted handles (a forged field handle stands in for any
// such route) and must be refused before any SQL runs — including when the
// source is a `none()` queryset that would otherwise return early — and
// leave the stored rows untouched. Plain columns of the same models keep
// working.
//
// # Environment requirement
//
// Pool startup validates the field-codec key ring, so
// `DJOGI_FIELD_CODEC_KEY_0` must hold 64 lowercase hex characters before
// this binary runs:
//
// ```text
// DJOGI_FIELD_CODEC_KEY_0=0000000000000000000000000000000000000000000000000000000000000001 \
//     cargo test -p djogi --features aes-codec --test field_codec_aes_transfers
// ```

#![cfg(feature = "aes-codec")]

use djogi::prelude::*;
use djogi::query::field::__macro_support::__make_field_ref;
use djogi::types::{DateTime, HeerId};

fn sentinel_id() -> HeerId {
    <HeerId as PrimaryKey>::sentinel()
}

/// An encrypted model with a plain column beside its encrypted ones.
#[model(table = "transfer_vaults", pk = HeerId, no_default)]
#[derive(Clone)]
pub struct TransferVault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted transfer token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted transfer note",
        codec = "aes256_gcm_v1"
    ))]
    pub memo: Option<String>,
}

/// A proxy over `transfer_vaults`, reading the encrypted column under its
/// parent's storage identity.
#[model(
    table = "transfer_vaults",
    pk = HeerId,
    no_default,
    proxy_for = TransferVault
)]
#[derive(Clone)]
pub struct TransferVaultView {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "proxy view of the encrypted transfer token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

/// A plain model whose text columns could receive a copy.
#[model(table = "transfer_notes", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct TransferNote {
    pub label: String,
    pub body: String,
}

fn vault(label: &str, token: &str) -> TransferVault {
    TransferVault {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: label.to_string(),
        token: token.to_string(),
        memo: Some(format!("{token}-memo")),
    }
}

fn note(label: &str, body: &str) -> TransferNote {
    TransferNote {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: label.to_string(),
        body: body.to_string(),
    }
}

fn assert_refused<T: std::fmt::Debug>(result: Result<T, DjogiError>, column: &str) {
    match result {
        Err(DjogiError::ProtectedOperand(err)) => {
            let text = err.to_string();
            assert!(text.contains(&format!("`{column}`")), "{text}");
        }
        other => panic!("expected a protected-operand refusal for `{column}`, got {other:?}"),
    }
}

/// Both rows still hold exactly what the model wrote.
async fn assert_untouched(ctx: &mut djogi::DjogiContext, vault_id: HeerId) {
    let stored = TransferVault::get(ctx, vault_id).await.expect("reload");
    assert_eq!(stored.token, "tok-a");
    assert_eq!(stored.memo.as_deref(), Some("tok-a-memo"));
    assert_eq!(TransferVault::objects().count(ctx).await.expect("count"), 1);
    assert_eq!(TransferNote::objects().count(ctx).await.expect("count"), 1);
}

#[djogi::djogi_test(sync_models = [TransferVault, TransferNote])]
async fn insert_select_refuses_every_encrypted_transfer(mut ctx: djogi::DjogiContext) {
    let stored = TransferVault::create(&mut ctx, vault("v-a", "tok-a"))
        .await
        .expect("create vault");
    TransferNote::create(&mut ctx, note("n-a", "body-a"))
        .await
        .expect("create note");
    let token = __make_field_ref::<TransferVault, String>(None, "token");
    let label = __make_field_ref::<TransferVault, String>(None, "label");

    // Plain into encrypted, through both terminals and on a `none()` source.
    let into_token = |source: QuerySet<TransferNote>| {
        source.insert_into::<TransferVault, _, _>(move |_, n| {
            vec![
                label.copy_from(n.label().as_insert_source()),
                token.copy_from(n.body().as_insert_source()),
            ]
        })
    };
    assert_refused(
        into_token(TransferNote::objects()).execute(&mut ctx).await,
        "token",
    );
    assert_refused(
        into_token(TransferNote::objects())
            .execute_returning(&mut ctx)
            .await,
        "token",
    );
    assert_refused(
        into_token(TransferNote::objects().none())
            .execute(&mut ctx)
            .await,
        "token",
    );

    // Encrypted into plain would copy ciphertext out as text.
    let leak = TransferVault::objects().insert_into::<TransferNote, _, _>(move |n, _| {
        vec![
            n.label().copy_from(label.as_insert_source()),
            n.body().copy_from(token.as_insert_source()),
        ]
    });
    assert_refused(leak.execute(&mut ctx).await, "token");

    // A conflict clause cannot reach an encrypted column through `EXCLUDED`.
    let upsert = TransferNote::objects()
        .insert_into::<TransferVault, _, _>(move |_, n| {
            vec![label.copy_from(n.label().as_insert_source())]
        })
        .on_conflict_do_update(ConflictTarget::columns([label]), move |_| {
            vec![label.conflict_set_expr::<TransferNote, _>(token.excluded())]
        });
    assert_refused(upsert.execute(&mut ctx).await, "token");

    assert_untouched(&mut ctx, stored.id).await;

    // Plain columns of the encrypted model still copy.
    let copied = TransferVault::objects()
        .filter(|f| f.memo().is_not_null())
        .insert_into::<TransferNote, _, _>(|n, v| {
            vec![
                n.label().copy_from(v.label().as_insert_source()),
                n.body().copy_from(v.label().as_insert_source()),
            ]
        })
        .execute(&mut ctx)
        .await
        .expect("a plain-column copy from an encrypted model");
    assert_eq!(copied, 1);
}

#[djogi::djogi_test(sync_models = [TransferVault, TransferNote])]
async fn merge_refuses_every_encrypted_match_copy_and_write(mut ctx: djogi::DjogiContext) {
    let stored = TransferVault::create(&mut ctx, vault("v-a", "tok-a"))
        .await
        .expect("create vault");
    TransferNote::create(&mut ctx, note("v-a", "body-a"))
        .await
        .expect("create note");
    let token = __make_field_ref::<TransferVault, String>(None, "token");
    let label = __make_field_ref::<TransferVault, String>(None, "label");
    let note_body = __make_field_ref::<TransferNote, String>(None, "body");
    let note_label = __make_field_ref::<TransferNote, String>(None, "label");
    let no_condition: Option<djogi::query::MergeWhenCondition<TransferNote, TransferVault>> = None;

    // Writing a plain value into the encrypted column, on a matching and
    // on a `none()` source.
    let write = |source: QuerySet<TransferNote>| {
        source
            .merge_into::<TransferVault, _, _>(move |_, _| label.merge_on_eq(note_label))
            .when_matched_and_update(no_condition.clone(), vec![token.merge_copy_from(note_body)])
    };
    assert_refused(
        write(TransferNote::objects()).execute(&mut ctx).await,
        "token",
    );
    assert_refused(
        write(TransferNote::objects().none())
            .execute(&mut ctx)
            .await,
        "token",
    );

    // Copying ciphertext out into a plain column, and matching on it.
    let no_vault_condition: Option<djogi::query::MergeWhenCondition<TransferVault, TransferNote>> =
        None;
    let copy_out = TransferVault::objects()
        .merge_into::<TransferNote, _, _>(move |_, _| note_label.merge_on_eq(label))
        .when_not_matched_then_insert(
            no_vault_condition.clone(),
            vec![
                note_label.merge_insert_from(label),
                note_body.merge_insert_from(token),
            ],
        );
    assert_refused(copy_out.execute(&mut ctx).await, "token");
    let match_on_token = TransferVault::objects()
        .merge_into::<TransferNote, _, _>(move |_, _| note_body.merge_on_eq(token))
        .when_matched_and_delete(no_vault_condition);
    assert_refused(match_on_token.execute(&mut ctx).await, "token");

    assert_untouched(&mut ctx, stored.id).await;

    // A merge over plain columns of the encrypted model still runs.
    let merged = TransferNote::objects()
        .merge_into::<TransferVault, _, _>(move |_, _| label.merge_on_eq(note_label))
        .when_matched_and_update(
            no_condition,
            vec![label.merge_set("v-a-merged".to_string())],
        )
        .execute(&mut ctx)
        .await
        .expect("a plain-column merge into an encrypted model");
    assert_eq!(merged.total_affected, 1);
    let reloaded = TransferVault::get(&mut ctx, stored.id)
        .await
        .expect("reload");
    assert_eq!(reloaded.label, "v-a-merged");
    assert_eq!(reloaded.token, "tok-a");
}

/// `UNION ALL` compares nothing and decodes every row under the model's
/// identity, so it works — through a proxy too. The deduplicating
/// operators compare ciphertext and are refused before SQL. A lateral
/// join decodes the proxy side under the owner's identity.
#[djogi::djogi_test(sync_models = [TransferVault, TransferNote])]
async fn set_operations_and_lateral_joins_decode_through_proxies(mut ctx: djogi::DjogiContext) {
    for (label, token) in [("v-a", "tok-a"), ("v-b", "tok-b")] {
        TransferVault::create(&mut ctx, vault(label, token))
            .await
            .expect("create vault");
    }
    TransferNote::create(&mut ctx, note("n-a", "body-a"))
        .await
        .expect("create note");

    let by_label = |label: &'static str| {
        TransferVaultView::objects().filter(move |f| f.label().eq(label.to_string()))
    };
    let mut rows = by_label("v-a")
        .union_all(by_label("v-b"))
        .fetch_all(&mut ctx)
        .await
        .expect("UNION ALL through a proxy");
    rows.sort_by(|a, b| a.label.cmp(&b.label));
    let tokens: Vec<&str> = rows.iter().map(|r| r.token.as_str()).collect();
    assert_eq!(tokens, ["tok-a", "tok-b"]);

    assert_refused(
        by_label("v-a")
            .union(by_label("v-b"))
            .fetch_all(&mut ctx)
            .await,
        "token",
    );
    assert_refused(
        by_label("v-a")
            .intersect(by_label("v-b"))
            .count(&mut ctx)
            .await,
        "token",
    );
    assert_refused(
        by_label("v-a")
            .except(by_label("v-b"))
            .first(&mut ctx)
            .await,
        "token",
    );

    let pairs = TransferNote::objects()
        .join_lateral(by_label("v-b"))
        .fetch_all(&mut ctx)
        .await
        .expect("lateral join onto a proxy");
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].0.body, "body-a");
    assert_eq!(pairs[0].1.token, "tok-b");

    let token = __make_field_ref::<TransferVaultView, String>(None, "token");
    assert_refused(
        TransferNote::objects()
            .join_lateral(
                TransferVaultView::objects().filter(move |_| token.eq("tok-b".to_string())),
            )
            .fetch_all(&mut ctx)
            .await,
        "token",
    );
}

// ── Visages ────────────────────────────────────────────────────────────────

/// Rejects one specific value, quoting it, as a careless codec might.
pub struct RejectsSentinel;

#[derive(Debug)]
pub struct RejectedValue(String);

impl std::fmt::Display for RejectedValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot present {}", self.0)
    }
}

impl std::error::Error for RejectedValue {}

impl djogi::presentation::PresentationCodecInfo<String> for RejectsSentinel {
    type Output = String;
}

impl djogi::presentation::TryPresentationCodec<String> for RejectsSentinel {
    type Error = RejectedValue;

    fn try_present(value: &String) -> Result<String, Self::Error> {
        if value.starts_with("reject") {
            Err(RejectedValue(value.clone()))
        } else {
            Ok(format!("ok:{}", value.len()))
        }
    }
}

/// Encrypted fields presented per scope: masked publicly, revealed
/// deliberately to admins, and through a fallible codec on export.
#[model(table = "presented_vaults", pk = HeerId, no_default)]
#[derive(Clone)]
pub struct PresentedVault {
    #[field(expose(public, admin, export))]
    pub label: String,
    #[field(
        expose(public, admin, export),
        protected(
            sensitivity = "secret",
            rationale = "encrypted token with per-scope presentation",
            codec = "aes256_gcm_v1",
            per_scope = {
                public = { presentation_codec = djogi::presentation::builtins::MaskString };
                admin = { presentation_codec = djogi::presentation::builtins::Identity };
                export = { try_presentation_codec = RejectsSentinel }
            }
        )
    )]
    pub token: String,
    #[field(
        expose(admin),
        protected(
            sensitivity = "secret",
            rationale = "nullable encrypted memo revealed to admins",
            codec = "aes256_gcm_v1",
            per_scope = { admin = { presentation_codec = djogi::presentation::builtins::Identity } }
        )
    )]
    pub memo: Option<String>,
}

fn presented(label: &str, token: &str, memo: Option<&str>) -> PresentedVault {
    PresentedVault {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: label.to_string(),
        token: token.to_string(),
        memo: memo.map(str::to_string),
    }
}

#[djogi::djogi_test(sync_models = [PresentedVault])]
async fn visages_decode_encrypted_fields_and_present_them_once(mut ctx: djogi::DjogiContext) {
    let with_memo = PresentedVault::create(&mut ctx, presented("p-a", "tok-alpha", Some("memo-a")))
        .await
        .expect("create");
    let without_memo = PresentedVault::create(&mut ctx, presented("p-b", "tok-beta", None))
        .await
        .expect("create");

    // A queried visage decodes the ciphertext under the model's identity and
    // presents it exactly as the in-memory conversion does.
    for model in [&with_memo, &without_memo] {
        let label = model.label.clone();
        let queried = PresentedVaultAdmin::filter(move |f| f.label().eq(label))
            .fetch_one(&mut ctx)
            .await
            .expect("admin visage read");
        let in_memory = PresentedVaultAdmin::from(model);
        assert_eq!(queried.token, model.token);
        assert_eq!(queried.token, in_memory.token);
        assert_eq!(queried.memo, model.memo);
        assert_eq!(queried.memo, in_memory.memo);

        let label = model.label.clone();
        let public = PresentedVaultPublic::filter(move |f| f.label().eq(label))
            .fetch_one(&mut ctx)
            .await
            .expect("public visage read");
        assert_eq!(public.token, PresentedVaultPublic::from(model).token);
        assert_ne!(
            public.token, model.token,
            "the public scope masks the token"
        );

        // `Debug` never prints an encrypted field, whatever its presentation.
        // A failure names the field, never the rendering that carried it.
        let debug = format!("{queried:?} {queried:#?} {public:?}");
        assert!(
            !debug.contains(&model.token),
            "`Debug` carries the decrypted `token` of {}",
            model.label
        );
        if let Some(memo) = &model.memo {
            assert!(
                !debug.contains(memo.as_str()),
                "`Debug` carries the decrypted `memo` of {}",
                model.label
            );
        }
        assert!(debug.contains(&model.label), "{debug}");
    }

    // The restricted handle filters on presence.
    let absent = PresentedVaultAdmin::filter(|f| f.memo().is_null())
        .fetch_all(&mut ctx)
        .await
        .expect("null test through the visage handle");
    assert_eq!(absent.len(), 1);
    assert_eq!(absent[0].label, "p-b");

    // A forged value operand is refused before SQL.
    let token = __make_field_ref::<PresentedVault, String>(None, "token");
    assert_refused(
        PresentedVaultAdmin::filter(move |_| token.eq("tok-alpha".to_string()))
            .fetch_all(&mut ctx)
            .await,
        "token",
    );
    assert_refused(
        PresentedVaultAdmin::order_by(move |_| token.asc())
            .count(&mut ctx)
            .await,
        "token",
    );

    // A failing presentation reports the codec's error type, never the value.
    let rejected = PresentedVault::create(&mut ctx, presented("p-c", "reject-me-token", None))
        .await
        .expect("create");
    let err = PresentedVaultExport::filter(|f| f.label().eq("p-c".to_string()))
        .fetch_one(&mut ctx)
        .await
        .expect_err("the export codec rejects this token");
    let text = format!("{err} {err:?}");
    assert!(
        !text.contains("reject-me-token"),
        "the presentation error carries the rejected value"
    );
    assert!(text.contains("RejectedValue"), "{text}");
    let in_memory = PresentedVaultExport::try_from(&rejected)
        .expect_err("the in-memory export rejects the same token");
    assert!(!format!("{in_memory} {in_memory:?}").contains("reject-me-token"));
}

// ── Joined and prefetched reads ────────────────────────────────────────────

/// An encrypted model keyed by a UUID-backed `RanjId`.
#[model(table = "ranj_secrets", pk = RanjId, no_default)]
#[derive(Clone)]
pub struct RanjSecret {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token behind a UUID key",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

#[model(table = "ranj_secret_notes", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct RanjSecretNote {
    pub body: String,
    pub secret: Option<ForeignKey<RanjSecret>>,
}

/// A plain model referencing the proxy, so a prefetch decodes proxy rows.
#[model(table = "transfer_vault_refs", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct TransferVaultRef {
    pub vault: ForeignKey<TransferVaultView>,
}

#[djogi::djogi_test(sync_models = [RanjSecret, RanjSecretNote])]
async fn select_related_decodes_children_of_any_key_type(mut ctx: djogi::DjogiContext) {
    let secret = RanjSecret::create(
        &mut ctx,
        RanjSecret {
            id: <djogi::types::RanjId as PrimaryKey>::sentinel(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            token: "ranj-token".to_string(),
        },
    )
    .await
    .expect("create secret");
    for (body, secret) in [
        ("linked", Some(ForeignKey::new(secret.id))),
        ("unlinked", None),
    ] {
        RanjSecretNote::create(
            &mut ctx,
            RanjSecretNote {
                id: sentinel_id(),
                created_at: DateTime::UNIX_EPOCH,
                updated_at: DateTime::UNIX_EPOCH,
                body: body.to_string(),
                secret,
            },
        )
        .await
        .expect("create note");
    }

    let mut rows = RanjSecretNote::objects()
        .select_related(RanjSecretNoteRelated::secret())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("select_related over a UUID-keyed encrypted child");
    rows.sort_by(|a, b| a.row.body.cmp(&b.row.body));
    let linked = rows[0]
        .get(RanjSecretNoteRelated::secret())
        .expect("the linked child materialises");
    assert_eq!(linked.token, "ranj-token");
    assert!(
        rows[1].get(RanjSecretNoteRelated::secret()).is_none(),
        "a NULL foreign key is a join miss"
    );
}

#[djogi::djogi_test(sync_models = [TransferVault, TransferVaultView, TransferVaultRef])]
async fn prefetch_decodes_a_proxy_under_the_owner_identity(mut ctx: djogi::DjogiContext) {
    let stored = TransferVault::create(&mut ctx, vault("v-p", "tok-prefetch"))
        .await
        .expect("create vault");
    TransferVaultRef::create(
        &mut ctx,
        TransferVaultRef {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            vault: ForeignKey::new(stored.id),
        },
    )
    .await
    .expect("create reference");
    let rows = TransferVaultRef::objects()
        .prefetch(TransferVaultRefRelated::vault())
        .fetch_all_prefetched(&mut ctx)
        .await
        .expect("prefetch a proxy target");
    let view = rows[0]
        .get(TransferVaultRefRelated::vault())
        .expect("the proxy row resolves");
    assert_eq!(view.token, "tok-prefetch");
}

/// Aliased result columns only locate a value: both sides of a pair join and
/// both snapshots of a returning update decode under the storage owner's
/// identity, through the parent and through its proxy alike.
#[djogi::djogi_test(sync_models = [TransferVault])]
async fn aliased_reads_decode_under_the_owner_identity(mut ctx: djogi::DjogiContext) {
    let stored = TransferVault::create(&mut ctx, vault("v-j", "tok-joined"))
        .await
        .expect("create vault");

    let pairs = TransferVault::objects()
        .cross_join_with(TransferVaultView::objects())
        .fetch_all(&mut ctx)
        .await
        .expect("pair join of a model and its proxy");
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].0.token, "tok-joined");
    assert_eq!(pairs[0].1.token, "tok-joined");

    let snapshots = TransferVaultView::objects()
        .filter(|f| f.label().eq("v-j".to_string()))
        .update(|f| f.label().set("v-j-renamed".to_string()))
        .execute_returning_pairs(&mut ctx)
        .await
        .expect("returning pairs through a proxy");
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].old.label, "v-j");
    assert_eq!(snapshots[0].new.label, "v-j-renamed");
    assert_eq!(snapshots[0].old.token, "tok-joined");
    assert_eq!(snapshots[0].new.token, "tok-joined");

    let deleted = TransferVaultView::objects()
        .filter(|f| f.label().eq("v-j-renamed".to_string()))
        .delete_returning(&mut ctx)
        .await
        .expect("returning delete through a proxy");
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].token, "tok-joined");
    assert!(TransferVault::get(&mut ctx, stored.id).await.is_err());
}
