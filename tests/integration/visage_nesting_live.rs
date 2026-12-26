//! Building a visage that nests a related visage from fetched rows.

use djogi::VisageError;
use djogi::prelude::*;

#[model(table = "nesting_owners", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct Owner {
    #[field(expose(public))]
    pub name: String,
    // Not exposed, so it must not reach the response.
    pub phone: String,
}

#[model(table = "nesting_depots", pk = HeerId, soft_deletable)]
#[derive(Debug, Clone)]
pub struct Depot {
    #[field(expose(public))]
    pub city: String,
    pub deleted_at: Option<DateTime>,
}

#[model(table = "nesting_vehicles", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Vehicle {
    #[field(expose(public, admin))]
    pub make: String,
    #[field(expose(public -> OwnerPublic))]
    pub owner_id: ForeignKey<Owner>,
    #[field(expose(public -> OwnerPublic))]
    pub driver_id: Option<ForeignKey<Owner>>,
    #[field(expose(admin -> DepotPublic))]
    pub depot_id: ForeignKey<Depot>,
    #[field(expose(public -> DepotPublic))]
    pub spare_depot_id: Option<ForeignKey<Depot>>,
}

#[model(table = "nesting_garages", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct Garage {
    #[field(expose(public))]
    pub street: String,
    #[field(expose(public))]
    pub open: bool,
}

/// Relations that point here load only open garages.
#[model(
    table = "nesting_garages",
    pk = HeerId,
    proxy_for = Garage,
    default_filter = |f| f.open.eq(true),
)]
#[derive(Debug, Clone)]
pub struct OpenGarage {
    #[field(expose(public))]
    pub street: String,
    #[field(expose(public))]
    pub open: bool,
}

#[model(table = "nesting_bookings", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Booking {
    #[field(expose(public -> OpenGaragePublic))]
    pub backup_id: Option<ForeignKey<OpenGarage>>,
    #[field(expose(admin -> OpenGaragePublic))]
    pub garage_id: ForeignKey<OpenGarage>,
}

/// Embedded whole, not through one of its visages.
#[model(table = "nesting_sponsors", pk = HeerId)]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Sponsor {
    pub name: String,
}

#[model(table = "nesting_profiles", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Profile {
    #[field(expose(public -> OwnerPublic))]
    pub owner_id: OneToOneField<Owner>,
    #[field(expose(public -> Sponsor))]
    pub sponsor_id: Option<ForeignKey<Sponsor>>,
}

struct Fixture {
    asha: Owner,
    ravi: Owner,
    open: Depot,
    closed: Depot,
}

async fn fixture(ctx: &mut DjogiContext) -> Fixture {
    let mut owners = Vec::new();
    for name in ["Asha", "Ravi"] {
        let owner = Owner {
            name: name.into(),
            phone: "555-0100".into(),
            ..Default::default()
        };
        owners.push(Owner::create(ctx, owner).await.expect("owner"));
    }
    let mut depots = Vec::new();
    for (city, deleted_at) in [("Pune", None), ("Agra", Some(DateTime::UNIX_EPOCH))] {
        let depot = Depot {
            city: city.into(),
            deleted_at,
            ..Default::default()
        };
        depots.push(Depot::create(ctx, depot).await.expect("depot"));
    }
    let [asha, ravi] = owners.try_into().expect("two owners");
    let [open, closed] = depots.try_into().expect("two depots");
    Fixture {
        asha,
        ravi,
        open,
        closed,
    }
}

async fn create_vehicle(
    ctx: &mut DjogiContext,
    owner: &Owner,
    driver: Option<&Owner>,
    depot: &Depot,
    spare: Option<&Depot>,
) {
    let vehicle = Vehicle {
        id: <HeerId as djogi::PrimaryKey>::sentinel(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        make: "Tata".into(),
        owner_id: ForeignKey::new(owner.id),
        driver_id: driver.map(|driver| ForeignKey::new(driver.id)),
        depot_id: ForeignKey::new(depot.id),
        spare_depot_id: spare.map(|depot| ForeignKey::new(depot.id)),
    };
    Vehicle::create(ctx, vehicle).await.expect("vehicle");
}

fn unresolved_field(error: VisageError) -> &'static str {
    match error {
        VisageError::UnresolvedRelation { field, .. } => field,
        other => panic!("expected UnresolvedRelation, got {other:?}"),
    }
}

fn missing_field(error: VisageError) -> &'static str {
    match error {
        VisageError::RelatedRowMissing { field, .. } => field,
        other => panic!("expected RelatedRowMissing, got {other:?}"),
    }
}

#[djogi::djogi_test(sync_models = [Owner, Depot, Vehicle])]
async fn prefetched_rows_build_a_nesting_visage(mut ctx: DjogiContext) {
    let f = fixture(&mut ctx).await;
    create_vehicle(&mut ctx, &f.asha, Some(&f.ravi), &f.open, None).await;

    let rows = Vehicle::objects()
        .prefetch(VehicleRelated::owner())
        .prefetch(VehicleRelated::driver())
        .fetch_all_prefetched(&mut ctx)
        .await
        .expect("rows");
    let vehicle = VehiclePublic::try_from(&rows[0]).expect("visage");

    assert_eq!(vehicle.make, "Tata");
    assert_eq!(vehicle.owner_id.name, "Asha");
    assert_eq!(vehicle.driver_id.as_ref().expect("driver").name, "Ravi");
    // A NULL relation needs no loading.
    assert!(vehicle.spare_depot_id.is_none());
    let json = serde_json::to_string(&vehicle).expect("json");
    assert!(!json.contains("555-0100"), "{json}");
}

#[djogi::djogi_test(sync_models = [Owner, Depot, Vehicle])]
async fn joined_rows_build_a_nesting_visage(mut ctx: DjogiContext) {
    let f = fixture(&mut ctx).await;
    create_vehicle(&mut ctx, &f.asha, Some(&f.ravi), &f.open, None).await;

    // One relation joined, the other prefetched beside it.
    let rows = Vehicle::objects()
        .select_related(VehicleRelated::owner())
        .prefetch(VehicleRelated::driver())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("rows");
    let vehicle = VehiclePublic::try_from(&rows[0]).expect("visage");

    assert_eq!(vehicle.owner_id.name, "Asha");
    assert_eq!(vehicle.driver_id.as_ref().expect("driver").name, "Ravi");
}

#[djogi::djogi_test(sync_models = [Owner, Depot, Vehicle])]
async fn a_relation_that_was_not_loaded_is_an_error(mut ctx: DjogiContext) {
    let f = fixture(&mut ctx).await;
    create_vehicle(&mut ctx, &f.asha, Some(&f.ravi), &f.open, None).await;

    let rows = Vehicle::objects()
        .select_related(VehicleRelated::owner())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("rows");
    // An optional relation too: the vehicle has a driver, so `None` would be
    // wrong.
    let error = VehiclePublic::try_from(&rows[0]).expect_err("driver not loaded");
    assert_eq!(unresolved_field(error), "driver_id");

    let error = VehiclePublic::try_from(&rows[0].row).expect_err("bare model");
    assert_eq!(unresolved_field(error), "owner_id");
}

#[djogi::djogi_test(sync_models = [Owner, Depot, Vehicle])]
async fn a_related_row_that_is_hidden_is_none_or_an_error(mut ctx: DjogiContext) {
    let f = fixture(&mut ctx).await;
    create_vehicle(&mut ctx, &f.asha, None, &f.closed, Some(&f.closed)).await;

    let prefetched = Vehicle::objects()
        .prefetch(VehicleRelated::owner())
        .prefetch(VehicleRelated::depot())
        .prefetch(VehicleRelated::spare_depot())
        .fetch_all_prefetched(&mut ctx)
        .await
        .expect("rows");
    let public = VehiclePublic::try_from(&prefetched[0]).expect("visage");
    assert!(public.spare_depot_id.is_none());
    let error = VehicleAdmin::try_from(&prefetched[0]).expect_err("soft-deleted depot");
    assert_eq!(missing_field(error), "depot_id");

    let joined = Vehicle::objects()
        .select_related(VehicleRelated::owner())
        .select_related(VehicleRelated::depot())
        .select_related(VehicleRelated::spare_depot())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("rows");
    let public = VehiclePublic::try_from(&joined[0]).expect("visage");
    assert!(public.spare_depot_id.is_none());
    let error = VehicleAdmin::try_from(&joined[0]).expect_err("soft-deleted depot");
    assert_eq!(missing_field(error), "depot_id");
}

#[djogi::djogi_test(sync_models = [Garage, OpenGarage, Booking])]
async fn a_row_outside_a_proxys_default_filter_is_hidden(mut ctx: DjogiContext) {
    let closed = Garage {
        street: "Dock Road".into(),
        open: false,
        ..Default::default()
    };
    let closed = Garage::create(&mut ctx, closed).await.expect("garage");
    let booking = Booking {
        id: <HeerId as djogi::PrimaryKey>::sentinel(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        backup_id: Some(ForeignKey::new(closed.id)),
        garage_id: ForeignKey::new(closed.id),
    };
    Booking::create(&mut ctx, booking).await.expect("booking");

    let prefetched = Booking::objects()
        .prefetch(BookingRelated::backup())
        .prefetch(BookingRelated::garage())
        .fetch_all_prefetched(&mut ctx)
        .await
        .expect("rows");
    let public = BookingPublic::try_from(&prefetched[0]).expect("visage");
    assert!(public.backup_id.is_none());
    let error = BookingAdmin::try_from(&prefetched[0]).expect_err("closed garage");
    assert_eq!(missing_field(error), "garage_id");

    let joined = Booking::objects()
        .select_related(BookingRelated::backup())
        .select_related(BookingRelated::garage())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("rows");
    let public = BookingPublic::try_from(&joined[0]).expect("visage");
    assert!(public.backup_id.is_none());
    let error = BookingAdmin::try_from(&joined[0]).expect_err("closed garage");
    assert_eq!(missing_field(error), "garage_id");
}

#[djogi::djogi_test(sync_models = [Owner, Sponsor, Profile])]
async fn one_to_one_and_full_peer_relations_nest(mut ctx: DjogiContext) {
    let owner = Owner {
        name: "Asha".into(),
        phone: "555-0100".into(),
        ..Default::default()
    };
    let owner = Owner::create(&mut ctx, owner).await.expect("owner");
    let sponsor = Sponsor {
        name: "Meera".into(),
        ..Default::default()
    };
    let sponsor = Sponsor::create(&mut ctx, sponsor).await.expect("sponsor");
    let profile = Profile {
        id: <HeerId as djogi::PrimaryKey>::sentinel(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        owner_id: OneToOneField::new(owner.id),
        sponsor_id: Some(ForeignKey::new(sponsor.id)),
    };
    Profile::create(&mut ctx, profile).await.expect("profile");

    let prefetched = Profile::objects()
        .prefetch(ProfileRelated::owner())
        .prefetch(ProfileRelated::sponsor())
        .fetch_all_prefetched(&mut ctx)
        .await
        .expect("rows");
    let public = ProfilePublic::try_from(&prefetched[0]).expect("visage");
    assert_eq!(public.owner_id.name, "Asha");
    assert_eq!(public.sponsor_id.expect("sponsor").name, "Meera");

    let joined = Profile::objects()
        .select_related(ProfileRelated::owner())
        .select_related(ProfileRelated::sponsor())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("rows");
    let public = ProfilePublic::try_from(&joined[0]).expect("visage");
    assert_eq!(public.owner_id.name, "Asha");
    assert_eq!(public.sponsor_id.expect("sponsor").name, "Meera");
}
