// A version that would be ignored is an error where it stands. Without the
// error its author would change it, and old rows would still be read.

use djogi::cache::CacheSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
#[cache_schema(version = "1")]
pub struct OnTheType(u8);

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
pub enum OnAVariant {
    #[default]
    Empty,
    #[cache_schema(version = "1")]
    First(u8),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
#[serde(into = "u8", from = "u8")]
pub struct Converted(#[cache_schema(version = "1")] u8);

impl From<u8> for Converted {
    fn from(value: u8) -> Self {
        Self(value)
    }
}

impl From<Converted> for u8 {
    fn from(value: Converted) -> Self {
        value.0
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
pub struct NotStored {
    #[serde(skip)]
    #[cache_schema(version = "1")]
    pub hidden: u8,
}

fn main() {}
