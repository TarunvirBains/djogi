//! Only `sql` that names a redacted column and nothing else is refused. An
//! expression built from the column compiles, and what it returns is the
//! author's responsibility.
use djogi::prelude::*;

#[model(table = "derived_from_redacted_owners")]
#[derive(Clone)]
#[derived(name = has_email, ty = "bool", scopes = [public], sql = "email IS NOT NULL", rust = "true")]
#[derived(name = domain, ty = "String", scopes = [public], sql = "split_part(email, '@', 2)", rust = "String::new()")]
#[derived(name = shouted, ty = "String", scopes = [public], sql = "upper(email)", rust = "String::new()")]
#[derived(name = shouted_as_text, ty = "String", scopes = [public], sql = "text(upper(email))", rust = "String::new()")]
#[derived(name = letters, ty = "i32", scopes = [public], sql = "int4(length(email))", rust = "0")]
#[derived(name = listed, ty = "String", scopes = [public], sql = "ARRAY[email]", rust = "String::new()")]
#[derived(name = missing, ty = "bool", scopes = [public], sql = "(SELECT email ISNULL)", rust = "false")]
#[derived(name = plain, ty = "String", scopes = [public], sql = "label", rust = "String::new()")]
pub struct Owner {
    #[field(protected(sensitivity = "pii", rationale = "contact address", redaction = "mask"))]
    pub email: String,
    pub label: String,
}

fn main() {}
