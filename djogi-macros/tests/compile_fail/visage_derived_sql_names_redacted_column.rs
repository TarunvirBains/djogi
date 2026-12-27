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

// Array casts, casts written as function calls, and a bare `SELECT` around the
// column return the stored value too.
#[model(table = "derived_redacted_readings")]
#[derive(Clone)]
#[derived(name = array_cast, ty = "String", scopes = [public], sql = "tags::text[]", rust = "String::new()")]
#[derived(name = array_call, ty = "String", scopes = [public], sql = "CAST(tags AS varchar(20)[3][])", rust = "String::new()")]
#[derived(name = array_word, ty = "String", scopes = [public], sql = "tags::text ARRAY[2]", rust = "String::new()")]
#[derived(name = array_type, ty = "String", scopes = [public], sql = "_text(tags)", rust = "String::new()")]
#[derived(name = as_date, ty = "String", scopes = [public], sql = "date(born_on)", rust = "String::new()")]
#[derived(name = as_int8, ty = "String", scopes = [public], sql = "int8(ssn)", rust = "String::new()")]
#[derived(name = as_member, ty = "String", scopes = [public], sql = "(ssn).int8", rust = "String::new()")]
#[derived(name = as_uuid, ty = "String", scopes = [public], sql = "uuid(token)", rust = "String::new()")]
#[derived(name = as_jsonb, ty = "String", scopes = [public], sql = "pg_catalog.jsonb(profile)", rust = "String::new()")]
#[derived(name = as_float, ty = "String", scopes = [public], sql = "float8(score)", rust = "String::new()")]
#[derived(name = as_bool, ty = "String", scopes = [public], sql = "bool(flag)", rust = "String::new()")]
#[derived(name = as_inet, ty = "String", scopes = [public], sql = "inet(address)", rust = "String::new()")]
#[derived(name = as_instant, ty = "String", scopes = [public], sql = "text(timestamptz(seen))", rust = "String::new()")]
#[derived(name = select_all, ty = "String", scopes = [public], sql = "(SELECT ALL ssn)", rust = "String::new()")]
#[derived(name = select_alias, ty = "String", scopes = [public], sql = "(SELECT ssn AS e)", rust = "String::new()")]
#[derived(name = select_bare_alias, ty = "String", scopes = [public], sql = "(SELECT DISTINCT ssn e)", rust = "String::new()")]
#[derived(name = as_cursor, ty = "String", scopes = [public], sql = "refcursor(token)", rust = "String::new()")]
pub struct Reading {
    #[field(protected(sensitivity = "pii", rationale = "labels", redaction = "drop"))]
    pub tags: String,
    #[field(protected(sensitivity = "pii", rationale = "birthday", redaction = "drop"))]
    pub born_on: String,
    #[field(protected(sensitivity = "pii", rationale = "government number", redaction = "drop"))]
    pub ssn: String,
    #[field(protected(sensitivity = "secret", rationale = "token", redaction = "drop"))]
    pub token: String,
    #[field(protected(sensitivity = "pii", rationale = "profile", redaction = "drop"))]
    pub profile: String,
    #[field(protected(sensitivity = "pii", rationale = "score", redaction = "drop"))]
    pub score: String,
    #[field(protected(sensitivity = "pii", rationale = "flag", redaction = "drop"))]
    pub flag: String,
    #[field(protected(sensitivity = "pii", rationale = "address", redaction = "drop"))]
    pub address: String,
    #[field(protected(sensitivity = "pii", rationale = "last seen", redaction = "drop"))]
    pub seen: String,
}

fn main() {}
