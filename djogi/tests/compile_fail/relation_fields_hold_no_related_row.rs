//! A relation field holds only the target's key, so it has no accessor for a
//! related row and no wrapper that could carry one. Related rows come from
//! `.prefetch(...)` and `.select_related(...)`, or from `fetch`.
use djogi::prelude::{ForeignKeyResolved, OneToOneFieldResolved};
use djogi::prelude::*;

#[model(table = "resolved_owners")]
#[derive(Debug, Clone)]
pub struct Owner {
    pub name: String,
}

fn read(one: ForeignKey<Owner>, unique: OneToOneField<Owner>) {
    let _ = one.resolved();
    let _ = unique.resolved();
    let _ = djogi::DjogiError::relation_unloaded("Owner", "owner_id");
}

fn main() {}
