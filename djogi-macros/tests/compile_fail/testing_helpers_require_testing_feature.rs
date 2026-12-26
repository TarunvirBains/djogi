// The `djogi::testing` helpers that read or write arbitrary tables, install
// a schema fixture, or read stored ciphertext and outbox payloads exist only
// with djogi's `testing` feature. This suite builds djogi without it, as an
// adopter's production build does, so none of them resolves.

use djogi::prelude::*;

#[model(table = "testing_helper_rows")]
#[derive(Clone)]
pub struct HelperRow {
    pub label: String,
}

async fn helpers(ctx: &mut DjogiContext, id: HeerIdDesc) {
    let _ = djogi::testing::stored_ciphertext_for_test::<HelperRow>(ctx, &id, "label").await;
    let _ = djogi::testing::outbox_rows_for_test(ctx, "testing_helper_rows_outbox").await;
    let _ = djogi::testing::clear_outbox_for_test(ctx, "testing_helper_rows_outbox").await;
    let _ = djogi::testing::install_accounts_balance_increment_trigger_for_test(ctx).await;
    let _: Option<djogi::testing::OutboxRowForTest> = None;
    let _: Option<djogi::testing::OutboxSeedForTest<'static>> = None;
    let _ = djogi::testing::insert_outbox_row_for_test;
}

fn main() {}
