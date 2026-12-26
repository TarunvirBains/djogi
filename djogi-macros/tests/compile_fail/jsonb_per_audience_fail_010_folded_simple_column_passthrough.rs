//! Simple-column passthrough under another case: Postgres folds an
//! unquoted name, so `sql = "METADATA"` reads the storage column
//! `metadata` and is rejected like the bare form.
//! docs/spec/jsonb-per-audience-schema.md §Error taxonomy extension.

use djogi::prelude::*;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct ProfileMetaAdmin {
    pub display_name: String,
    pub stripe_customer_id: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct ProfileMetaPublic {
    pub display_name: String,
}

#[model(table = "jpa_fail_010_profiles")]
#[derive(Model, Debug, Clone)]
#[derived(
    name   = metadata,
    ty     = "Jsonb<ProfileMetaPublic>",
    scopes = [public],
    sql    = "METADATA",
    rust   = "Jsonb::new(ProfileMetaPublic { display_name: model.metadata.data.display_name.clone() })",
)]
pub struct Profile {
    #[field(expose(self_view, admin, export))]
    pub metadata: Jsonb<ProfileMetaAdmin>,
}

fn main() {}
