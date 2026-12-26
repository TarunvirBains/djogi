//! How a generated visage conversion reads the related rows of its source.

use crate::model::Model;
use crate::relation::prefetch::RelatedMap;
use crate::relation::{JoinedRow, PrefetchedRow};

/// What a source holds for one relation.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelatedRow<'a, T> {
    /// The relation was not requested when the row was fetched.
    NotLoaded,
    /// The relation was requested and no related row was found.
    Missing,
    /// The related row.
    Loaded(&'a T),
}

/// A source of related rows for a generated visage conversion.
#[doc(hidden)]
pub trait RelatedRows {
    fn related<T: Model + 'static>(&self, source_column: &str) -> RelatedRow<'_, T>;
}

/// The related rows of a bare model value: none.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct NoRelatedRows;

impl RelatedRows for NoRelatedRows {
    fn related<T: Model + 'static>(&self, _source_column: &str) -> RelatedRow<'_, T> {
        RelatedRow::NotLoaded
    }
}

impl<M: Model> RelatedRows for PrefetchedRow<M> {
    fn related<T: Model + 'static>(&self, source_column: &str) -> RelatedRow<'_, T> {
        lookup(self.relations(), source_column)
    }
}

impl<M: Model> RelatedRows for JoinedRow<M> {
    fn related<T: Model + 'static>(&self, source_column: &str) -> RelatedRow<'_, T> {
        lookup(self.relations(), source_column)
    }
}

fn lookup<'a, T: Model + 'static>(rows: &'a RelatedMap, source_column: &str) -> RelatedRow<'a, T> {
    match rows.get(source_column) {
        None => RelatedRow::NotLoaded,
        Some(None) => RelatedRow::Missing,
        Some(Some(row)) => row
            .downcast_ref::<T>()
            .map_or(RelatedRow::NotLoaded, RelatedRow::Loaded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::protected::test_models::{ENTRY_COLUMNS, VAULT_COLUMNS, fake_storage_model};
    use std::collections::HashMap;

    fake_storage_model!(Vault, "vaults", VAULT_COLUMNS);
    fake_storage_model!(Entry, "entries", ENTRY_COLUMNS);

    fn kind<T>(row: RelatedRow<'_, T>) -> &'static str {
        match row {
            RelatedRow::NotLoaded => "not loaded",
            RelatedRow::Missing => "missing",
            RelatedRow::Loaded(_) => "loaded",
        }
    }

    #[test]
    fn a_map_entry_decides_what_a_source_holds() {
        let mut relations: RelatedMap = HashMap::new();
        relations.insert("empty_id", None);
        relations.insert("vault_id", Some(Box::new(Vault)));
        let row = PrefetchedRow::new(Entry, relations);

        assert_eq!(kind(row.related::<Vault>("vault_id")), "loaded");
        assert_eq!(kind(row.related::<Vault>("empty_id")), "missing");
        assert_eq!(kind(row.related::<Vault>("other_id")), "not loaded");
        // A row of another type is never read as a missing one, which an
        // optional relation would turn into `None`.
        assert_eq!(kind(row.related::<Entry>("vault_id")), "not loaded");
    }

    #[test]
    fn a_bare_model_has_no_related_rows() {
        assert_eq!(
            kind(NoRelatedRows.related::<Vault>("vault_id")),
            "not loaded"
        );
    }
}
