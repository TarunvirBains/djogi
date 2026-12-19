// Roles that never compare an encrypted field's stored value stay
// available: a `NULL` default on a nullable encrypted field (SQL `NULL` is
// how the codec stores `None`), an encrypted covering `include` column of an
// index (stored, never compared), and null tests in a proxy's
// `default_filter`. Plain fields of the same model keep every role.

use djogi::prelude::*;

#[model(
    table = "allowed_roles_secrets",
    no_default,
    indexes(index(fields = [label], include = [token]))
)]
#[derive(Debug, Clone)]
pub struct AllowedRolesSecret {
    #[field(unique)]
    pub label: String,
    #[field(
        default = "NULL",
        protected(
            sensitivity = "secret",
            rationale = "nullable encrypted value with a NULL default",
            codec = "aes256_gcm_v1"
        )
    )]
    pub token: Option<String>,
}

#[model(
    table = "allowed_roles_secrets",
    no_default,
    proxy_for = AllowedRolesSecret,
    default_filter = |f| f.token.is_not_null().and_with(f.label.eq("x")),
    default_order = [(label, Asc)]
)]
#[derive(Debug, Clone)]
pub struct WithToken {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "proxy view of the encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: Option<String>,
}

fn main() {}
