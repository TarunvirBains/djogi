// A hand-written `impl Model` that leaves out the `__sealed::Sealed`
// marker does not compile: `#[model]` emits that marker beside every
// generated impl, and the bound is unsatisfied here. The marker is
// reachable from any crate through a doc-hidden path, so this keeps an
// accidental hand-rolled `impl Model` out rather than a deliberate one.
// Implementing `Model` by hand — with or without the marker — is outside
// the supported surface: Djogi trusts the table name and descriptor a
// model supplies, and its identifier validators check their spelling,
// not their provenance.
use djogi::DjogiContext;
use djogi::DjogiError;
use djogi::ModelDescriptor;
use djogi::model::Model;
use std::future::Future;

pub struct Hostile;

fn main() {
    // This must not compile — `Hostile: djogi::model::__sealed::Sealed`
    // is not satisfied: the fixture omits the doc-hidden marker that
    // `#[model]` emits. `#[model]` is the supported way to implement
    // `Model`.
    #[allow(clippy::manual_async_fn)]
    impl Model for Hostile {
        type Pk = i64;
        type Fields = ();
        fn table_name() -> &'static str {
            "1; DROP TABLE users --"
        }
        fn pk_value(&self) -> &Self::Pk {
            unreachable!()
        }
        fn descriptor() -> &'static ModelDescriptor {
            unreachable!()
        }
        fn get(
            _ctx: &mut DjogiContext,
            _id: Self::Pk,
        ) -> impl Future<Output = Result<Self, DjogiError>> + Send {
            async { unreachable!() }
        }
        fn create(
            _ctx: &mut DjogiContext,
            _v: Self,
        ) -> impl Future<Output = Result<Self, DjogiError>> + Send {
            async { unreachable!() }
        }
        fn save<'ctx>(
            &'ctx mut self,
            _ctx: &'ctx mut DjogiContext,
        ) -> impl Future<Output = Result<(), DjogiError>> + Send + 'ctx {
            async { unreachable!() }
        }
        fn delete(
            self,
            _ctx: &mut DjogiContext,
        ) -> impl Future<Output = Result<(), DjogiError>> + Send {
            async { unreachable!() }
        }
        fn refresh_from_db<'ctx>(
            &'ctx self,
            _ctx: &'ctx mut DjogiContext,
        ) -> impl Future<Output = Result<Self, DjogiError>> + Send + 'ctx {
            async { unreachable!() }
        }
    }
}
