// Every supported `Option` / `Tracked` field shape binds, decodes and
// dirty-tracks according to its declared wrapper order.
//
// The five shapes are `T`, `Option<T>`, `Tracked<T>`, `Option<Tracked<T>>`
// and `Tracked<Option<T>>`. `Option<Tracked<T>>` and `Tracked<Option<T>>`
// store the same nullable column but are different Rust types: decoding must
// rebuild the declared order, and `save` writes a `Tracked<Option<T>>`
// column only when it is dirty (the outer `Tracked` observes `None` <->
// `Some`), while an `Option<Tracked<T>>` column is written on every save.
//
// The model uses `u8`, which binds through a widened `SMALLINT` carrier, so
// the shapes are exercised on the path that converts values instead of
// binding them as declared. `String` columns cover the direct path.
//
// # No raw SQL
//
// Every value is written and read through the typed surface, so this file
// lives under `tests/integration/`.

use djogi::prelude::*;
use djogi::types::{DateTime, HeerId};

#[model(table = "wrapper_shape_levels", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct WrapperShapeLevels {
    pub bare: u8,
    pub nullable: Option<u8>,
    pub tracked: Tracked<u8>,
    pub nullable_tracked: Option<Tracked<u8>>,
    pub tracked_nullable: Tracked<Option<u8>>,
    pub tracked_nullable_label: Tracked<Option<String>>,
}

/// Plain values of every column, for comparisons that ignore dirty flags.
#[derive(Debug, PartialEq, Eq)]
struct Values {
    bare: u8,
    nullable: Option<u8>,
    tracked: u8,
    nullable_tracked: Option<u8>,
    tracked_nullable: Option<u8>,
    tracked_nullable_label: Option<String>,
}

impl Values {
    fn of(row: &WrapperShapeLevels) -> Self {
        Self {
            bare: row.bare,
            nullable: row.nullable,
            tracked: *row.tracked,
            nullable_tracked: row.nullable_tracked.as_ref().map(|t| **t),
            tracked_nullable: *row.tracked_nullable,
            tracked_nullable_label: (*row.tracked_nullable_label).clone(),
        }
    }
}

fn levels(present: bool) -> WrapperShapeLevels {
    WrapperShapeLevels {
        id: <HeerId as PrimaryKey>::sentinel(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        bare: 200,
        nullable: present.then_some(201),
        tracked: Tracked::new(202),
        nullable_tracked: present.then(|| Tracked::new(203)),
        tracked_nullable: Tracked::new(present.then_some(204)),
        tracked_nullable_label: Tracked::new(present.then(|| "label".to_string())),
    }
}

fn present_values() -> Values {
    Values {
        bare: 200,
        nullable: Some(201),
        tracked: 202,
        nullable_tracked: Some(203),
        tracked_nullable: Some(204),
        tracked_nullable_label: Some("label".to_string()),
    }
}

fn absent_values() -> Values {
    Values {
        bare: 200,
        nullable: None,
        tracked: 202,
        nullable_tracked: None,
        tracked_nullable: None,
        tracked_nullable_label: None,
    }
}

#[djogi::djogi_test(sync_models = [WrapperShapeLevels])]
async fn every_shape_round_trips_values_and_nulls(mut ctx: djogi::DjogiContext) {
    let present = WrapperShapeLevels::create(&mut ctx, levels(true))
        .await
        .expect("create with every column present");
    assert_eq!(Values::of(&present), present_values());
    let absent = WrapperShapeLevels::create(&mut ctx, levels(false))
        .await
        .expect("create with every nullable column NULL");
    assert_eq!(Values::of(&absent), absent_values());

    let fetched = WrapperShapeLevels::get(&mut ctx, present.id)
        .await
        .expect("get present");
    assert_eq!(Values::of(&fetched), present_values());
    // Decoding builds clean `Tracked` wrappers in the declared order.
    assert!(!fetched.tracked.is_dirty());
    assert!(!fetched.tracked_nullable.is_dirty());
    assert!(
        fetched
            .nullable_tracked
            .as_ref()
            .is_some_and(|t| !t.is_dirty())
    );

    let fetched_absent = WrapperShapeLevels::get(&mut ctx, absent.id)
        .await
        .expect("get absent");
    assert_eq!(Values::of(&fetched_absent), absent_values());
}

#[djogi::djogi_test(sync_models = [WrapperShapeLevels])]
async fn save_writes_dirty_tracked_columns_and_clears_to_null(mut ctx: djogi::DjogiContext) {
    let mut row = WrapperShapeLevels::create(&mut ctx, levels(true))
        .await
        .expect("create");

    // Clear every nullable column; the outer `Tracked` columns become dirty
    // through `DerefMut`, `Option<Tracked<_>>` is replaced wholesale.
    row.nullable = None;
    row.nullable_tracked = None;
    *row.tracked_nullable = None;
    *row.tracked_nullable_label = None;
    *row.tracked = 99;
    row.save(&mut ctx).await.expect("save clears to NULL");
    assert!(!row.tracked.is_dirty());
    assert!(!row.tracked_nullable.is_dirty());

    let cleared = WrapperShapeLevels::get(&mut ctx, row.id)
        .await
        .expect("re-read after clearing");
    assert_eq!(
        Values::of(&cleared),
        Values {
            tracked: 99,
            ..absent_values()
        }
    );

    // NULL back to values.
    let mut row = cleared;
    row.nullable = Some(11);
    row.nullable_tracked = Some(Tracked::new(12));
    *row.tracked_nullable = Some(13);
    *row.tracked_nullable_label = Some("again".to_string());
    row.save(&mut ctx).await.expect("save sets values again");
    let restored = WrapperShapeLevels::get(&mut ctx, row.id)
        .await
        .expect("re-read after restoring");
    assert_eq!(
        Values::of(&restored),
        Values {
            bare: 200,
            nullable: Some(11),
            tracked: 99,
            nullable_tracked: Some(12),
            tracked_nullable: Some(13),
            tracked_nullable_label: Some("again".to_string()),
        }
    );
}

#[djogi::djogi_test(sync_models = [WrapperShapeLevels])]
async fn clean_tracked_columns_are_not_rewritten(mut ctx: djogi::DjogiContext) {
    let original = WrapperShapeLevels::create(&mut ctx, levels(true))
        .await
        .expect("create");
    let mut stale = WrapperShapeLevels::get(&mut ctx, original.id)
        .await
        .expect("stale copy");

    // Another writer changes the `Tracked` columns.
    let mut writer = WrapperShapeLevels::get(&mut ctx, original.id)
        .await
        .expect("writer copy");
    *writer.tracked = 7;
    *writer.tracked_nullable = None;
    writer.save(&mut ctx).await.expect("writer save");

    // Saving the stale copy without touching its `Tracked` columns leaves the
    // writer's values in place; untracked columns are always written.
    stale.bare = 1;
    stale.save(&mut ctx).await.expect("stale save");
    assert_eq!(*stale.tracked, 7, "clean Tracked<T> column not rewritten");
    assert_eq!(
        *stale.tracked_nullable, None,
        "clean Tracked<Option<T>> column not rewritten"
    );
    assert_eq!(stale.bare, 1);
}

#[djogi::djogi_test(sync_models = [WrapperShapeLevels])]
async fn bulk_and_create_with_id_paths_bind_every_shape(mut ctx: djogi::DjogiContext) {
    let created = WrapperShapeLevels::bulk_create(&mut ctx, vec![levels(true), levels(false)])
        .await
        .expect("bulk_create");
    assert_eq!(Values::of(&created[0]), present_values());
    assert_eq!(Values::of(&created[1]), absent_values());

    let mut flipped = levels(false);
    flipped.id = created[0].id;
    let upserted = WrapperShapeLevels::bulk_upsert(&mut ctx, vec![flipped], &["id"])
        .await
        .expect("bulk_upsert");
    assert_eq!(Values::of(&upserted[0]), absent_values());

    let id = <HeerId as PrimaryKeyDbGen>::generate(&mut ctx)
        .await
        .expect("pre-generate an id");
    let with_id = WrapperShapeLevels::create_with_id(&mut ctx, id, levels(true))
        .await
        .expect("create_with_id");
    assert_eq!(Values::of(&with_id), present_values());
}
