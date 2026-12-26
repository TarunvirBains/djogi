// Relations that point at a proxy model load only the rows the proxy's
// `default_filter` keeps, whichever loader reads them.

use djogi::prelude::*;

#[model(table = "loader_owner", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct Owner {
    pub name: String,
    pub active: bool,
}

#[model(
    table = "loader_owner",
    pk = HeerId,
    proxy_for = Owner,
    default_filter = |f| f.active.eq(true),
)]
#[derive(Debug, Clone)]
pub struct ActiveOwner {
    pub name: String,
    pub active: bool,
}

/// Has an `active` column of its own, so the proxy's filter must resolve in
/// the owner's table.
#[model(table = "loader_car", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Car {
    pub plate: String,
    pub active: bool,
    pub owner_id: ForeignKey<ActiveOwner>,
}

#[model(table = "loader_club", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct Club {
    pub name: String,
}

#[model(table = "loader_membership", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Membership {
    pub club_id: ForeignKey<Club>,
    pub owner_id: ForeignKey<ActiveOwner>,
}

djogi::many_to_many!(
    Club,
    ActiveOwner,
    through = Membership,
    this_fk = club_id,
    that_fk = owner_id,
    relation = "members",
);

/// An active and an inactive owner.
async fn seed_owners(ctx: &mut DjogiContext) -> [Owner; 2] {
    let mut owners = Vec::new();
    for (name, active) in [("kept", true), ("hidden", false)] {
        let owner = Owner {
            name: name.into(),
            active,
            ..Default::default()
        };
        owners.push(Owner::create(ctx, owner).await.expect("create owner"));
    }
    owners.try_into().expect("two owners")
}

/// One car per owner. The car of the active owner is itself inactive.
async fn seed_cars(ctx: &mut DjogiContext) {
    for owner in seed_owners(ctx).await {
        let car = Car {
            id: <HeerId as PrimaryKey>::sentinel(),
            created_at: djogi::DateTime::UNIX_EPOCH,
            updated_at: djogi::DateTime::UNIX_EPOCH,
            plate: owner.name.clone(),
            active: !owner.active,
            owner_id: ForeignKey::new(owner.id),
        };
        Car::create(ctx, car).await.expect("create car");
    }
}

/// Each car's plate and the name of the owner loaded for it.
const LOADED: [(&str, Option<&str>); 2] = [("hidden", None), ("kept", Some("kept"))];

#[djogi::djogi_test(sync_models = [Owner, ActiveOwner, Car])]
async fn prefetch_applies_the_proxys_default_filter(mut ctx: DjogiContext) {
    seed_cars(&mut ctx).await;
    let rows = Car::objects()
        .order_by(|f| f.plate().asc())
        .prefetch(CarRelated::owner())
        .fetch_all_prefetched(&mut ctx)
        .await
        .expect("prefetch");
    let loaded: Vec<_> = rows
        .iter()
        .map(|car| {
            let owner = car.get(CarRelated::owner());
            (car.row.plate.as_str(), owner.map(|o| o.name.as_str()))
        })
        .collect();
    assert_eq!(loaded, LOADED);
}

#[djogi::djogi_test(sync_models = [Owner, ActiveOwner, Car])]
async fn select_related_applies_the_proxys_default_filter(mut ctx: DjogiContext) {
    seed_cars(&mut ctx).await;
    let rows = Car::objects()
        .order_by(|f| f.plate().asc())
        .select_related(CarRelated::owner())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("select_related");
    let loaded: Vec<_> = rows
        .iter()
        .map(|car| {
            let owner = car.get(CarRelated::owner());
            (car.row.plate.as_str(), owner.map(|o| o.name.as_str()))
        })
        .collect();
    assert_eq!(loaded, LOADED);
}

#[djogi::djogi_test(sync_models = [Owner, ActiveOwner, Club, Membership])]
async fn many_to_many_applies_the_proxys_default_filter(mut ctx: DjogiContext) {
    let club = Club::create(
        &mut ctx,
        Club {
            name: "club".into(),
            ..Default::default()
        },
    )
    .await
    .expect("create club");
    for owner in seed_owners(&mut ctx).await {
        let membership = Membership {
            id: <HeerId as PrimaryKey>::sentinel(),
            created_at: djogi::DateTime::UNIX_EPOCH,
            updated_at: djogi::DateTime::UNIX_EPOCH,
            club_id: ForeignKey::new(club.id),
            owner_id: ForeignKey::new(owner.id),
        };
        Membership::create(&mut ctx, membership)
            .await
            .expect("create membership");
    }
    let members = club.members(&mut ctx).await.expect("members");
    let names: Vec<_> = members.iter().map(|owner| owner.name.as_str()).collect();
    assert_eq!(names, ["kept"]);
}

#[model(table = "loader_partner", pk = HeerId, soft_deletable)]
#[derive(Debug, Clone)]
pub struct Partner {
    pub name: String,
    pub deleted_at: Option<djogi::DateTime>,
}

#[model(table = "loader_partnership", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Partnership {
    pub club_id: ForeignKey<Club>,
    pub partner_id: ForeignKey<Partner>,
}

djogi::many_to_many!(
    Club,
    Partner,
    through = Partnership,
    this_fk = club_id,
    that_fk = partner_id,
    relation = "partners",
);

async fn seed_club(ctx: &mut DjogiContext) -> Club {
    let club = Club {
        name: "club".into(),
        ..Default::default()
    };
    Club::create(ctx, club).await.expect("create club")
}

#[djogi::djogi_test(sync_models = [Club, Partner, Partnership])]
async fn many_to_many_skips_soft_deleted_targets(mut ctx: DjogiContext) {
    let club = seed_club(&mut ctx).await;
    for (name, deleted_at) in [
        ("present", None),
        ("deleted", Some(djogi::DateTime::UNIX_EPOCH)),
    ] {
        let partner = Partner {
            name: name.into(),
            deleted_at,
            ..Default::default()
        };
        let partner = Partner::create(&mut ctx, partner)
            .await
            .expect("create partner");
        let partnership = Partnership {
            id: <HeerId as PrimaryKey>::sentinel(),
            created_at: djogi::DateTime::UNIX_EPOCH,
            updated_at: djogi::DateTime::UNIX_EPOCH,
            club_id: ForeignKey::new(club.id),
            partner_id: ForeignKey::new(partner.id),
        };
        Partnership::create(&mut ctx, partnership)
            .await
            .expect("create partnership");
    }
    let partners = club.partners(&mut ctx).await.expect("partners");
    let names: Vec<_> = partners.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["present"]);
}
