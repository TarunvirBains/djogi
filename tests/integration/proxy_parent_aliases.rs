//! A proxy's parent is the model its `proxy_for` type resolves to, so an
//! import alias, a type alias and an aliased intermediate proxy all name
//! the same parent model: the descriptors, the storage registry a pool
//! build runs, migration projection and the proxies' reads agree.

use djogi::prelude::*;

mod fleet {
    use djogi::prelude::*;

    #[model(table = "alias_vehicles", pk = HeerId)]
    #[derive(Debug, Clone)]
    pub struct Vehicle {
        pub plate: String,
    }
}

use fleet::Vehicle as Base;

/// A proxy whose parent is named through an import alias.
#[model(table = "alias_vehicles", pk = HeerId, proxy_for = Base)]
#[derive(Debug, Clone)]
pub struct Truck {
    pub plate: String,
}

type Motor = fleet::Vehicle;

/// A proxy whose parent is named through a type alias.
#[model(table = "alias_vehicles", pk = HeerId, proxy_for = Motor)]
#[derive(Debug, Clone)]
pub struct Van {
    pub plate: String,
}

use self::Truck as Hauler;

/// A proxy of a proxy, named through an import alias.
#[model(table = "alias_vehicles", pk = HeerId, proxy_for = Hauler)]
#[derive(Debug, Clone)]
pub struct Tipper {
    pub plate: String,
}

#[test]
fn aliased_proxy_parents_record_the_parent_model() {
    assert_eq!(Truck::descriptor().proxy_for, Some("Vehicle"));
    assert_eq!(Van::descriptor().proxy_for, Some("Vehicle"));
    assert_eq!(Tipper::descriptor().proxy_for, Some("Truck"));
}

#[test]
fn the_storage_registry_accepts_aliased_proxy_parents() {
    use djogi::__private::inventory;
    djogi::storage_identity::validate_storage_registry(inventory::iter::<djogi::ModelDescriptor>)
        .expect("every proxy parent is a registered model");
}

#[test]
fn migration_projection_accepts_aliased_proxy_parents() {
    let projected =
        djogi::migrate::project_from_inventory().expect("aliased proxy parents project");
    let buckets = projected
        .values()
        .filter(|schema| schema.models.contains_key("alias_vehicles"))
        .count();
    assert_eq!(buckets, 1, "the shared table is created once");
}

/// Building the test's pool runs the storage registry; each proxy reads the
/// row its parent wrote.
#[djogi::djogi_test(sync_models = [fleet::Vehicle])]
async fn aliased_proxies_read_their_parents_rows(mut ctx: djogi::DjogiContext) {
    let vehicle = fleet::Vehicle::create(
        &mut ctx,
        fleet::Vehicle {
            plate: "alias-1".to_owned(),
            ..Default::default()
        },
    )
    .await
    .expect("create through the parent");
    let truck = Truck::get(&mut ctx, vehicle.id)
        .await
        .expect("read as a truck");
    let van = Van::get(&mut ctx, vehicle.id).await.expect("read as a van");
    let tipper = Tipper::get(&mut ctx, vehicle.id)
        .await
        .expect("read as a tipper");
    assert_eq!(
        (
            truck.plate.as_str(),
            van.plate.as_str(),
            tipper.plate.as_str()
        ),
        ("alias-1", "alias-1", "alias-1")
    );
}
