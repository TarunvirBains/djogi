// An update assignment carries the model whose field built it. A plain
// `Vec<u8>` column of another model binds as `BYTEA`, the same SQL type as
// an encrypted column, so an untyped assignment named `token` could write
// arbitrary bytes into `Vault`'s ciphertext column. Both the queryset
// update and the generated `bulk_update` accept only assignments built
// from their own model's fields.

use djogi::prelude::*;

#[model(table = "typed_assignment_vaults", no_default)]
#[derive(Debug, Clone)]
pub struct Vault {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

#[model(table = "typed_assignment_blobs", no_default)]
#[derive(Debug, Clone)]
pub struct RawToken {
    pub token: Vec<u8>,
}

async fn foreign_assignments(ctx: &mut djogi::DjogiContext, ids: Vec<HeerIdDesc>) {
    let _ = Vault::objects().update(|_| RawTokenFields::default().token().set(vec![1, 2, 3]));
    let _ = Vault::bulk_update(ctx, ids, |_| {
        vec![RawTokenFields::default().token().set(vec![4, 5, 6])]
    })
    .await;
}

fn main() {}
