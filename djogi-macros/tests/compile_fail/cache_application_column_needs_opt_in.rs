// Djogi cannot tell how an application's own column type behaves without field
// names, so a model holding one is refused where it is written out.

use djogi::cache::CacheColumn;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Email(String);

fn stored<T: CacheColumn>() {}

fn main() {
    stored::<Vec<Email>>();
}
