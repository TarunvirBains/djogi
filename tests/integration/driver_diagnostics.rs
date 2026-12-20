//! Driver-level diagnostics carry no query values.
//!
//! `tokio-postgres` logs every bound parameter with `Debug` at `log` debug
//! level — before encoding, so even a parameter whose type check then
//! fails — and logs SQL text when it prepares a statement; the connection
//! logs server notices verbatim. This binary installs process-global `log`
//! and `tracing` collectors, runs a statement whose parameter binds, one
//! whose parameter fails its type check, one carrying an interval value,
//! and one that draws a server warning, and checks that no value reaches
//! either channel while the structural records do.

use djogi::prelude::*;
use djogi::types::{DateTime, HeerId};
use std::fmt::Write as _;
use std::sync::Mutex;

const CANARY: &str = "driver-canary-91c4";
const CANARY_MICROS: i64 = 9_191_919_191;

static LOG_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct LogCapture;

impl log::Log for LogCapture {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let line = format!("{} {}", record.target(), record.args());
        LOG_LINES.lock().expect("log capture").push(line);
    }

    fn flush(&self) {}
}

static LOG_CAPTURE: LogCapture = LogCapture;

/// Records every `tracing` event as `target field=value ...`.
struct EventCapture;

struct FieldText(String);

impl tracing::field::Visit for FieldText {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, " {}={value:?}", field.name());
    }
}

impl tracing::Subscriber for EventCapture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = FieldText(event.metadata().target().to_string());
        event.record(&mut text);
        EVENTS.lock().expect("event capture").push(text.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[model(table = "driver_canary_rows", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct CanaryRow {
    pub label: String,
    pub payload: Vec<u8>,
}

#[model(
    table = "driver_notice_rows",
    pk = HeerId,
    no_default,
    tenant_key = "org_id"
)]
#[derive(Debug, Clone)]
pub struct NoticeRow {
    pub org_id: String,
}

#[djogi::djogi_test(sync_models = [CanaryRow, NoticeRow])]
async fn driver_diagnostics_carry_no_values(mut ctx: djogi::DjogiContext) {
    log::set_logger(&LOG_CAPTURE).expect("install the log capture");
    log::set_max_level(log::LevelFilter::Debug);
    tracing::subscriber::set_global_default(EventCapture).expect("install the event capture");

    // A parameter that binds.
    let matched = CanaryRow::objects()
        .filter(|f| f.label().eq(CANARY))
        .count(&mut ctx)
        .await
        .expect("a bound text parameter");
    assert_eq!(matched, 0);

    // A parameter whose type check fails: text bound against `BYTEA`.
    let mismatched = djogi::query::field::__macro_support::__make_field_ref::<CanaryRow, String>(
        None, "payload",
    );
    let err = CanaryRow::objects()
        .filter(|_| mismatched.eq(CANARY.to_string()))
        .count(&mut ctx)
        .await
        .expect_err("text cannot bind to a BYTEA column");
    let err_text = format!("{err} {err:?}");
    assert!(
        !err_text.contains(CANARY),
        "the bind error formats the bound value"
    );

    // An interval value is bound, not inlined into the SQL text.
    let window = time::Duration::microseconds(CANARY_MICROS);
    CanaryRow::objects()
        .filter_expr(|f| {
            (f.created_at().as_expr() + Expr::literal(window))
                .lt(Expr::<DateTime>::literal(DateTime::UNIX_EPOCH))
        })
        .count(&mut ctx)
        .await
        .expect("an interval parameter");

    // `SET LOCAL` outside a transaction draws a server warning (25P01).
    let _ = NoticeRow::get_insecurely(&mut ctx, HeerId::from_i64(1).expect("id")).await;

    // Give the connection task a moment to record the asynchronous notice.
    for _ in 0..50 {
        if EVENTS
            .lock()
            .expect("events")
            .iter()
            .any(|e| e.contains("server notice"))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // The canary checks run first and name the leak, never the line that
    // carried it; once they pass, printing the captured lines is safe.
    let logs = LOG_LINES.lock().expect("logs").clone();
    for line in &logs {
        assert!(!line.contains(CANARY), "a log line carried a bound value");
        assert!(
            !line.contains(&CANARY_MICROS.to_string()),
            "a log line carried the interval value"
        );
        assert!(
            !line.contains("SET LOCAL can only be used"),
            "the driver logged a server notice's text: {line}"
        );
    }
    assert!(
        logs.iter()
            .any(|line| line.contains("executing statement") && line.contains("<redacted>")),
        "the driver's parameter log must have been captured, redacted: {logs:#?}"
    );

    let events = EVENTS.lock().expect("events").clone();
    for event in &events {
        assert!(!event.contains(CANARY), "an event carried a bound value");
        assert!(
            !event.contains("SET LOCAL can only be used"),
            "an event carried a notice's text: {event}"
        );
    }
    assert!(
        events
            .iter()
            .any(|e| e.contains("server notice") && e.contains("25P01")),
        "the notice must be recorded structurally: {events:#?}"
    );
}
