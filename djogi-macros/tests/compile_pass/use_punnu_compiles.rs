// `DjogiContext::use_punnu` compile-pass fixture.
//
// Witnesses that `ctx.use_punnu(&p)` resolves to the expected signature for
// a cache-eligible model:
//
//   fn(&DjogiContext, &Arc<Punnu<T>>) -> Arc<Punnu<T>>
//
// `use_punnu` is a method on `DjogiContext`, not a macro expansion; the
// fixture lives with the other cache compile-pass checks because the lihaaf
// harness owns this bucket and the type-witness pattern is the same. The
// method spells `sassi::Punnu` directly in `djogi/src/context/mod.rs`;
// adopters reach it through the re-exported `djogi::cache::Punnu` path, which
// is what this fixture uses.
//
// Every lihaaf compile-fixture must have `fn main` so the stored binary can
// link.
//
// See also: `punnu_boot_hook_emitted.rs` for the boot-hook compile-pass check.

use djogi::prelude::*;

// Minimal fixture model — must be cache-eligible (a pk and no field encrypted
// at rest).
#[model(table = "use_punnu_compile_pass_rows")]
#[derive(Debug, Clone)]
pub struct UsePunnuRow {
    pub value: String,
}

fn _accept_use_punnu<T: ::djogi::cache::CacheEligible>() {
    fn _signature_check<U: ::djogi::cache::CacheEligible>(
        ctx: &::djogi::DjogiContext,
        p: &::std::sync::Arc<::djogi::cache::Punnu<U>>,
    ) -> ::std::sync::Arc<::djogi::cache::Punnu<U>> {
        ctx.use_punnu(p)
    }
    let _: fn(
        &::djogi::DjogiContext,
        &::std::sync::Arc<::djogi::cache::Punnu<T>>,
    ) -> ::std::sync::Arc<::djogi::cache::Punnu<T>> = _signature_check::<T>;
}

fn main() {
    _accept_use_punnu::<UsePunnuRow>();
}
