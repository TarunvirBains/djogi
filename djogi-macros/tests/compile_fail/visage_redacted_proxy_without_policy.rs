//! A proxy that maps a column its parent redacts must repeat the policy;
//! without it the proxy's visages would carry the stored value.
use djogi::prelude::*;

#[model(table = "owners")]
#[derive(Debug, Clone)]
pub struct Owner {
    #[field(protected(sensitivity = "pii", rationale = "contact address", redaction = "mask"))]
    pub email: String,
}

#[model(table = "owners", proxy_for = Owner)]
#[derive(Debug, Clone)]
pub struct ActiveOwner {
    #[field(expose(public))]
    pub email: String,
}

fn main() {}
