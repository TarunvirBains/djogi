// A change of what a cached row means that leaves the text of every column
// unchanged: rows stored before it are rejected.
//
// No database: the rows are built in memory.

use djogi::prelude::*;
use sassi::WireFormatError;
use sassi::wire::{self, WireForm};
use serde::Deserialize;

/// `row` as an entry of `B`, as if `A` had been changed into it.
fn stored_as<A: WireForm, B: WireForm>(row: &A) -> Vec<u8> {
    let bytes = wire::to_vec(row).unwrap();
    // The header holds the length of the name and schema, then both as text.
    let length = usize::from(u16::from_le_bytes([bytes[12], bytes[13]]));
    let (named, body) = bytes[14..].split_at(length);
    let schema = &named[A::cache_type_name().len()..];
    let named = [B::cache_type_name().as_bytes(), schema].concat();
    let length = u16::try_from(named.len()).unwrap().to_le_bytes();
    [&bytes[..12], &length, &named, body].concat()
}

fn assert_rejected<A: WireForm, B: WireForm + std::fmt::Debug>(row: &A) {
    wire::from_slice::<A>(&stored_as::<A, A>(row)).unwrap_or_else(|err| panic!("{err}"));
    let read = wire::from_slice::<B>(&stored_as::<A, B>(row));
    assert!(
        matches!(read, Err(WireFormatError::SchemaMismatch { .. })),
        "{read:?}"
    );
}

#[model(table = "layout_users", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct User {
    pub name: String,
}

#[model(table = "layout_teams", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Team {
    pub name: String,
}

mod owned_by_user {
    use super::*;
    use User as Owner;

    #[model(table = "layout_notes", serialize)]
    #[derive(Clone, Debug, Deserialize)]
    pub struct Note {
        pub owner: Option<ForeignKey<Owner>>,
    }
}

mod owned_by_team {
    use super::*;
    use Team as Owner;

    #[model(table = "layout_notes", serialize)]
    #[derive(Clone, Debug, Deserialize)]
    pub struct Note {
        pub owner: Option<ForeignKey<Owner>>,
    }
}

/// The key of a user is not the key of a team.
#[test]
fn an_alias_for_another_key_target_is_rejected() {
    let key = serde_json::from_str("\"77\"").unwrap();
    assert_rejected::<_, owned_by_team::Note>(&owned_by_user::Note {
        owner: Some(ForeignKey::new(key)),
        ..Default::default()
    });
}

mod orders {
    use super::*;

    #[model(table = "layout_orders", serialize)]
    #[derive(Clone, Debug, Deserialize)]
    pub struct Sale {
        pub total: i32,
    }
}

mod quotes {
    use super::*;

    #[model(table = "layout_quotes", serialize)]
    #[derive(Clone, Debug, Deserialize)]
    pub struct Sale {
        pub total: i32,
    }
}

/// Rows of the old table are not rows of the new one.
#[test]
fn a_model_moved_to_another_table_is_rejected() {
    assert_rejected::<_, quotes::Sale>(&orders::Sale {
        total: 4,
        ..Default::default()
    });
}
