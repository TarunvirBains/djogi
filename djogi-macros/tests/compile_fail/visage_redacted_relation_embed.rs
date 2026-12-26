//! A relation field with a redaction policy cannot be embedded: a presentation
//! codec applies to scalar fields only.
use djogi::prelude::*;

#[model(table = "redacted_relation_owner")]
#[derive(Debug, Clone)]
pub struct Owner {
    #[field(expose(public))]
    pub name: String,
}

#[model(table = "redacted_relation_vehicle", no_default)]
#[derive(Debug, Clone)]
pub struct Vehicle {
    #[field(
        expose(public -> OwnerPublic),
        protected(sensitivity = "pii", rationale = "who owns it", redaction = "drop")
    )]
    pub owner: ForeignKey<Owner>,
}

fn main() {}
