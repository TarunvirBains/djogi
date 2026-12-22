//! Exercise the live catalog with the same descriptors and a stricter snapshot.
use djogi::migrate::{BucketKey, VerifySeverity, project_from_inventory, verify, verify_bucket};
use djogi::prelude::*;

djogi::apps! {
    #[app(database = "main")]
    pub struct Directory;
}

#[model(table = "contacts", app = Directory)]
#[derive(Debug, Clone)]
pub struct Contact {
    #[field(unique)]
    pub handle: String,
    pub nickname: String,
}

#[djogi::djogi_test(sync_models = [Contact])]
async fn verify_detects_missing_column_uniqueness(mut ctx: djogi::DjogiContext) {
    djogi::migrate::bootstrap_ledger(&mut ctx).await.unwrap();
    let bucket = BucketKey {
        database: "main".into(),
        app: "directory".into(),
    };
    let mut snapshot = project_from_inventory().unwrap().remove(&bucket).unwrap();
    let policy = djogi::config::PolicyConfig::default();
    let clean = verify_bucket(&mut ctx, &bucket, &snapshot, &policy, true, true)
        .await
        .unwrap();
    assert!(
        clean
            .diagnostics
            .iter()
            .all(|d| !matches!(d.code.as_str(), "D610" | "D611")),
        "the matching inline constraint should verify cleanly: {:?}",
        clean.diagnostics
    );

    // Reproduce drift without mutating the live catalog. A missing constraint
    // and a column with identical type and nullability look the same to pg_attribute.
    let columns = &mut snapshot.models.get_mut("contacts").unwrap().columns;
    columns
        .iter_mut()
        .find(|c| c.name == "nickname")
        .unwrap()
        .unique = true;
    for report in [
        verify(&mut ctx, &snapshot).await.unwrap(),
        verify_bucket(&mut ctx, &bucket, &snapshot, &policy, true, true)
            .await
            .unwrap(),
    ] {
        assert!(
            report.diagnostics.iter().any(|d| d.code == "D610"
                && d.severity == VerifySeverity::Error
                && d.location.as_deref() == Some("index:contacts_nickname_key")),
            "a missing column constraint must fail verification: {:?}",
            report.diagnostics
        );
    }
}
