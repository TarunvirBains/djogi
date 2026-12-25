// Compile-fail fixture for a parameter token in `#[computed(sql = "...")]`.
//
// A computed expression has no parameters of its own, so `$1` would read a
// value bound by the surrounding query.

use djogi::prelude::*;

#[model(table = "computed_parameter_vehicles")]
#[derive(Debug, Clone)]
pub struct Vehicle {
    pub base_price: f64,
    #[computed(sql = "base_price * $1")]
    pub scaled_price: f64,
}

fn main() {}
