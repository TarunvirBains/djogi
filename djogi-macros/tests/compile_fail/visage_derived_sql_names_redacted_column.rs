//! A `#[derived]` entry whose `sql` only names a column with a redaction
//! policy would put the stored value into a visage without the presentation
//! codec that `expose(...)` requires (E_DJG_VDF_018). Proxies are refused too,
//! also for a column they do not declare.
use djogi::prelude::*;

#[model(table = "derived_redacted_owners")]
#[derive(Clone)]
#[derived(name = bare, ty = "String", scopes = [public], sql = "email", rust = "String::new()")]
#[derived(name = converted, ty = "String", scopes = [public], sql = "EMAIL::text", rust = "String::new()")]
#[derived(name = qualified, ty = "String", scopes = [public], sql = "derived_redacted_owners.\"email\"", rust = "String::new()")]
#[derived(name = whole_row, ty = "String", scopes = [public], sql = "derived_redacted_owners::text", rust = "String::new()")]
#[derived(name = escaped, ty = "String", scopes = [public], sql = "U&\"email\"", rust = "String::new()")]
pub struct Owner {
    #[field(protected(sensitivity = "pii", rationale = "contact address", redaction = "mask"))]
    pub email: String,
    pub label: String,
}

#[model(table = "derived_redacted_owners", proxy_for = Owner)]
#[derive(Clone)]
#[derived(name = unmapped, ty = "String", scopes = [public], sql = "email", rust = "String::new()")]
pub struct LabelledOwner {
    pub label: String,
}

#[model(table = "derived_redacted_owners", proxy_for = LabelledOwner)]
#[derive(Clone)]
#[derived(name = through_a_chain, ty = "String", scopes = [public], sql = "email", rust = "String::new()")]
pub struct ChainedOwner {
    pub label: String,
}

// A policy declared only on a proxy applies to that proxy and to its proxies.
#[model(table = "derived_redacted_owners", proxy_for = Owner)]
#[derive(Clone)]
pub struct GuardedOwner {
    #[field(protected(sensitivity = "pii", rationale = "contact address", redaction = "mask"))]
    pub email: String,
    #[field(protected(sensitivity = "pii", rationale = "display name", redaction = "drop"))]
    pub label: String,
}

#[model(table = "derived_redacted_owners", proxy_for = GuardedOwner)]
#[derive(Clone)]
#[derived(name = added_by_the_parent, ty = "String", scopes = [public], sql = "label", rust = "String::new()")]
pub struct NarrowOwner {
    #[field(protected(sensitivity = "pii", rationale = "contact address", redaction = "mask"))]
    pub email: String,
}

fn main() {}
