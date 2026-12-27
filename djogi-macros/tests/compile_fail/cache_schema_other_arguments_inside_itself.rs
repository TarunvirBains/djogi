// `Tree<u8>` inside `Tree<A>` is another type, and its schema would need itself.

use djogi::cache::CacheSchema;
use djogi::jsonb::Jsonb;
use djogi::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
pub enum Tree<A> {
    #[default]
    Empty,
    Leaf(A),
    Node(Box<Tree<u8>>),
}

#[model(table = "gardens", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Garden {
    #[field(cache_json)]
    pub tree: Jsonb<Tree<i32>>,
}

fn main() {
    let pool = djogi::cache::Punnu::<Garden>::builder().build();
    let _ = pool.export_entries_postcard();
}
