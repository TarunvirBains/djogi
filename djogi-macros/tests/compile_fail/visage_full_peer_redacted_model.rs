//! A visage cannot embed the whole of a model that declares a redaction policy.
use djogi::prelude::*;

#[model(table = "redacted_full_peer_owner")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Owner {
    #[field(protected(sensitivity = "pii", rationale = "contact address", redaction = "mask"))]
    pub email: String,
}

#[model(table = "redacted_full_peer_vehicle", no_default)]
#[derive(Debug, Clone)]
pub struct Vehicle {
    #[field(expose(admin -> Owner))]
    pub owner: ForeignKey<Owner>,
}

fn main() {}
