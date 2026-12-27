// A model's rows come back from a serialized cache entry exactly as they went
// in: for every column type, through the L2 backends and the snapshots, and
// whatever serde attributes shape the model's JSON.
//
// No database: the rows are built in memory.

use bytes::BytesMut;
use djogi::cache::CacheSchema;
use djogi::jsonb::{Jsonb, MirJzSON};
use djogi::prelude::*;
use djogi::types::{HeerIdRecencyBiased, RanjIdRecencyBiased};
use postgres_types::{FromSql, IsNull, ToSql, Type};
use rust_decimal::Decimal;
use sassi::{
    BackendKeyspace, CacheBackend, FileBackend, JSahibON, MemoryBackend, Punnu, SnapshotMode,
    WireFormatError,
    wire::{self, WireForm},
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt::Write as _;
use uuid::Uuid;

type BoxError = Box<dyn std::error::Error + Sync + Send>;

fn at(micros: i64) -> DateTime {
    DateTime::from_unix_timestamp_nanos(i128::from(micros) * 1000).unwrap()
}

fn day(julian: i32) -> Date {
    Date::from_julian_day(julian).unwrap()
}

/// Writes `row` through every serialized path and compares what comes back.
async fn assert_round_trips<T>(label: &str, row: T)
where
    T: WireForm + Clone + PartialEq + std::fmt::Debug,
    T::Id: Serialize + DeserializeOwned,
{
    let id = row.id();
    let keyspace = BackendKeyspace {
        namespace: None,
        type_name: T::cache_type_name(),
    };
    let dir = tempfile::tempdir().unwrap();
    let memory = MemoryBackend::default();
    let file = FileBackend::new(dir.path());
    let backends: [&dyn CacheBackend<T>; 2] = [&memory, &file];
    for backend in backends {
        backend.put(&keyspace, &id, &row, None).await.unwrap();
        let read = backend.get(&keyspace, &id).await;
        assert_eq!(read.unwrap().as_ref(), Some(&row), "{label}: backend");
    }
    for mode in [SnapshotMode::EntriesOnly, SnapshotMode::WithInternalState] {
        let source = Punnu::<T>::builder().build();
        source.insert(row.clone()).await.unwrap();
        let bytes = source.snapshot_postcard(mode).unwrap();
        let restored = Punnu::<T>::builder().build();
        restored.restore_postcard(&bytes).unwrap();
        assert_eq!(
            restored.get(&id).as_deref(),
            Some(&row),
            "{label}: {mode:?}"
        );
    }
}

#[model(table = "wire_riders", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireRider {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    pub score: i32,
    #[serde(rename = "extra")]
    pub bonus: Option<i32>,
}

#[tokio::test]
async fn an_omitted_field_does_not_shift_the_others() {
    for nickname in [None, Some("Tag".to_string())] {
        for bonus in [None, Some(0), Some(-1)] {
            let row = WireRider {
                nickname: nickname.clone(),
                score: 0,
                bonus,
                ..Default::default()
            };
            assert_round_trips("rider", row).await;
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, CacheSchema)]
pub struct Specs {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seats: Option<i64>,
}

#[derive(DjogiEnum, Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[djogi_enum(name = "wire_level")]
#[serde(rename_all = "snake_case")]
pub enum Level {
    #[default]
    Low,
    VeryHigh,
}

#[model(table = "wire_scalars", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct WireScalars {
    pub text: String,
    pub flag: bool,
    pub tiny: i8,
    pub byte: u8,
    pub small: i16,
    pub medium: i32,
    pub big: i64,
    pub unsigned: u64,
    pub real: f32,
    pub double: f64,
    pub price: Decimal,
    pub uuid: Uuid,
    pub at: Option<DateTime>,
    pub day: Option<Date>,
    pub every: Interval,
    pub level: Level,
    pub address: Option<std::net::IpAddr>,
    pub owner: Option<ForeignKey<WireRider>>,
    pub twin: Option<OneToOneField<WireRider>>,
    pub heer: Option<HeerId>,
    pub ranj: Option<RanjId>,
    pub note: Tracked<String>,
}

const RANJ: &str = "01890a5d-ac96-874b-8cce-b302099a8057";

fn extreme_scalars() -> WireScalars {
    WireScalars {
        text: "é\0".into(),
        flag: true,
        tiny: i8::MIN,
        byte: u8::MAX,
        small: i16::MIN,
        medium: i32::MIN,
        big: i64::MIN,
        unsigned: u64::MAX,
        real: f32::MIN_POSITIVE,
        double: f64::NEG_INFINITY,
        price: "-1.5000".parse().unwrap(),
        uuid: Uuid::max(),
        at: Some(at(1_767_323_045_123_456)),
        day: Some(day(0)),
        every: Interval::new(1, -2, 3),
        level: Level::VeryHigh,
        address: Some("::1".parse().unwrap()),
        owner: Some(ForeignKey::new(HeerIdRecencyBiased::from_i64(9).unwrap())),
        twin: Some(OneToOneField::new(
            HeerIdRecencyBiased::from_i64(8).unwrap(),
        )),
        heer: Some(HeerId::from_i64(i64::MAX).unwrap()),
        ranj: Some(RanjId::from_uuid(RANJ.parse().unwrap()).unwrap()),
        note: Tracked::new("n".to_string()),
        ..Default::default()
    }
}

#[tokio::test]
async fn scalar_columns() {
    assert_round_trips("defaults", WireScalars::default()).await;
    let row = extreme_scalars();
    // The scale of a decimal is part of its value.
    let read: WireScalars = wire::from_slice(&wire::to_vec(&row).unwrap()).unwrap();
    assert_eq!(read.price.scale(), 4);
    assert_stored_as(&row, EXTREME_SCALARS);
    assert_round_trips("extremes", row).await;
}

/// The columns above as stored. `time`, `uuid` and HeeRanjId decide the form of
/// their types: if an update of one changes these bytes, change the `SHAPE` of
/// that column type too, so that stored rows are rejected. The same holds for the
/// other constants below.
const EXTREME_SCALARS: &str = "\
    00e41e0100000000000000e41e010000000000000003c3a9000180ffffff03ffffffff0f\
    ffffffffffffffffff01ffffffffffffffffff0100008000000000000000f0ff00000480\
    983a0000000000000000000010ffffffffffffffffffffffffffffffff01d41f02030405\
    8094ef3a00000001d149c802020306010101000000000000000000000000000000010112\
    011001feffffffffffffffff01011001890a5dac96874b8cceb302099a8057016e";

/// Compares the stored form of `row`, without the header, with `expected`.
fn assert_stored_as<T: WireForm>(row: &T, expected: &str) {
    let bytes = wire::to_vec(row).unwrap();
    let name_len = u16::from_le_bytes([bytes[12], bytes[13]]) as usize;
    let mut body = String::new();
    for byte in &bytes[14 + name_len..] {
        write!(body, "{byte:02x}").unwrap();
    }
    assert_eq!(body, expected);
}

#[model(table = "wire_documents", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct WireDocument {
    #[field(cache_json)]
    pub specs: Jsonb<Specs>,
    #[field(cache_json)]
    pub maybe_specs: Option<Jsonb<Specs>>,
    #[field(cache_json)]
    pub raw: Value,
    #[field(cache_json)]
    pub maybe_raw: Option<Value>,
    #[field(cache_json)]
    pub tracked_raw: Tracked<Option<Value>>,
    #[field(cache_json)]
    pub raw_tracked: Option<Tracked<Value>>,
}

#[tokio::test]
async fn json_columns() {
    let specs = |value| serde_json::from_value::<Jsonb<Specs>>(value).unwrap();
    let huge: Value = serde_json::from_str("123456789012345678901234567890.1230").unwrap();
    let raw = [
        Value::Null,
        json!({"a": [1, -2, 0.5, null, true, "s"], "b": {}}),
        huge,
    ];
    for raw in raw {
        // A stored JSON null is not SQL NULL.
        for maybe_raw in [None, Some(raw.clone())] {
            let row = WireDocument {
                specs: specs(json!({"name": "a", "later": {"k": [null, 1.50]}})),
                maybe_specs: Some(specs(json!({"name": "b", "seats": 4}))),
                raw: raw.clone(),
                tracked_raw: Tracked::new(maybe_raw.clone()),
                raw_tracked: maybe_raw.clone().map(Tracked::new),
                maybe_raw,
                ..Default::default()
            };
            assert_round_trips("document", row).await;
        }
    }
}

#[model(table = "wire_arrays", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct WireArrays {
    pub blob: Vec<u8>,
    pub texts: Vec<String>,
    pub flags: Vec<bool>,
    pub ints: Vec<i64>,
    pub reals: Vec<f32>,
    pub prices: Vec<Decimal>,
    pub uuids: Vec<Uuid>,
    pub times: Vec<DateTime>,
    pub days: Vec<Date>,
    pub heers: Vec<HeerIdRecencyBiased>,
    pub ranjs: Vec<RanjIdRecencyBiased>,
}

const ARRAYS: &str = "\
    00e41e0100000000000000e41e010000000000000004007f80ff0200017802010006ffff\
    ffffffffffffff010100fe018002feffffffffffffffff0102cdcccc3d00000080020000\
    02006e000000000000000000000000000080ffffffffffffffffffffffff011000000000\
    00000000000000000000000002e41e0100000000000000e21eed02173b3b988cebdc0300\
    000001d41fe802010a011001890a5dac96874b8cceb302099a8057";

#[tokio::test]
async fn array_columns() {
    assert_round_trips("empty", WireArrays::default()).await;
    let row = WireArrays {
        blob: vec![0, 127, 128, 255],
        texts: vec![String::new(), "x".into()],
        flags: vec![true, false],
        ints: vec![i64::MIN, -1, 0, 127, 128, i64::MAX],
        reals: vec![0.1, -0.0],
        prices: vec!["1.10".parse().unwrap(), Decimal::MIN],
        uuids: vec![Uuid::nil()],
        times: vec![at(0), at(-1)],
        days: vec![day(2_461_401)],
        heers: vec![HeerIdRecencyBiased::from_i64(5).unwrap()],
        ranjs: vec![RanjIdRecencyBiased::from_uuid(RANJ.parse().unwrap()).unwrap()],
        ..Default::default()
    };
    assert_stored_as(&row, ARRAYS);
    assert_round_trips("filled", row).await;
}

#[model(table = "wire_ranges", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct WireRanges {
    pub ints: Range<i32>,
    pub bigs: Option<Range<i64>>,
    pub prices: Range<Decimal>,
    pub times: Range<DateTime>,
    pub local_times: Range<time::PrimitiveDateTime>,
    pub days: Range<Date>,
}

const RANGES: &str = "\
    00e41e0100000000000000e41e010000000000000000020112000102020001000002000a\
    00000000000000000000000100000000ffffffffffffffffffffffff0000e41e01000000\
    0000000000e41e01000000e8070000000000d149c8020000000001d149c9020000000000\
    01d41f0100d41f0200";

#[tokio::test]
async fn range_columns() {
    assert_round_trips("empty", WireRanges::default()).await;
    let row = WireRanges {
        ints: Range::inclusive_exclusive(1, 9),
        bigs: Some(Range::new(RangeBound::Unbounded, RangeBound::Unbounded)),
        prices: Range::exclusive("0.10".parse().unwrap(), Decimal::MAX),
        times: Range::inclusive(at(0), at(1)),
        local_times: Range::inclusive_exclusive(day(0).midnight(), day(1).midnight()),
        days: Range::exclusive_inclusive(day(2_461_042), day(2_461_043)),
        ..Default::default()
    };
    assert_stored_as(&row, RANGES);
    assert_round_trips("bounded", row).await;
}

primary_key! {
    pub struct WireCode(i64);
    sql_type = "BIGINT";
    default_sql = "wire_code_next()";
}

#[model(table = "wire_loose", pk = WireCode, serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct WireLoose {
    #[mirjzson(justification = "the sender owns the shape of this payload")]
    pub payload: Option<MirJzSON>,
    pub vector: djogi::fts::TsVector,
    pub parent: Option<ForeignKey<WireLoose>>,
}

// `MirJzSON` has no `PartialEq`; its JSON text decides.
impl PartialEq for WireLoose {
    fn eq(&self, other: &Self) -> bool {
        serde_json::to_string(self).unwrap() == serde_json::to_string(other).unwrap()
    }
}

const LOOSE: &str = "\
    09e41e0100000000000000e41e0100000000000000010702016106040202020304000000\
    000000e03f00016204000000000000f03f0827636174273a314101feffffffffffffffff\
    01";

#[tokio::test]
async fn a_custom_key_and_an_unstructured_document() {
    let row = WireLoose {
        id: WireCode(-5),
        payload: Some(MirJzSON::try_from(json!({"a": [1, -2, 0.5, null], "b": 1.0})).unwrap()),
        vector: djogi::fts::TsVector("'cat':1A".into()),
        parent: Some(ForeignKey::new(WireCode(i64::MAX))),
        ..Default::default()
    };
    assert_stored_as(&row, LOOSE);
    assert_round_trips("loose", row).await;
}

/// A document nested deeper than `JSahibON::MAX_DEPTH` is an error on both
/// sides; an entry nobody vetted must not exhaust the stack.
#[test]
fn a_deeply_nested_document_is_an_error() {
    let row = |payload| WireLoose {
        payload,
        ..Default::default()
    };
    let nested = |levels| {
        let inner = (0..levels).fold(JSahibON::Null, |inner, _| JSahibON::Array(vec![inner]));
        Some(MirJzSON::from(inner))
    };
    let bytes = wire::to_vec(&row(nested(JSahibON::MAX_DEPTH))).unwrap();
    wire::from_slice::<WireLoose>(&bytes).unwrap();
    wire::to_vec(&row(nested(JSahibON::MAX_DEPTH + 1))).unwrap_err();

    let without = wire::to_vec(&row(None)).unwrap();
    let with = wire::to_vec(&row(nested(0))).unwrap();
    let at = without.iter().zip(&with).position(|(a, b)| a != b).unwrap();
    // `Some`, then arrays of one element.
    let mut bytes = without[..at].to_vec();
    bytes.push(1);
    bytes.extend([6, 1].repeat(200_000));
    bytes.push(0);
    bytes.extend(&without[at + 1..]);
    wire::from_slice::<WireLoose>(&bytes).unwrap_err();
}

/// An update that has no stored form removes the row it replaces: another
/// process must not read the old one as current.
#[tokio::test]
async fn an_update_that_cannot_be_stored_removes_the_old_row() {
    let dir = tempfile::tempdir().unwrap();
    let process = || {
        Punnu::<WireLoose>::builder()
            .backend(FileBackend::new(dir.path()))
            .build()
    };
    let nested = |levels| {
        let inner = (0..levels).fold(JSahibON::Null, |inner, _| JSahibON::Array(vec![inner]));
        WireLoose {
            payload: Some(MirJzSON::from(inner)),
            ..Default::default()
        }
    };
    let (old, new) = (nested(1), nested(JSahibON::MAX_DEPTH + 1));
    let id = sassi::Cacheable::id(&old);
    let writer = process();
    writer.insert(old.clone()).await.unwrap();
    assert_eq!(
        process().get_async(&id).await.unwrap().as_deref(),
        Some(&old)
    );
    writer.insert(new.clone()).await.unwrap();
    assert_eq!(process().get_async(&id).await.unwrap(), None);
    assert_eq!(writer.get(&id).as_deref(), Some(&new));
}

/// A scalar an application defines itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, CacheSchema)]
#[serde(transparent)]
pub struct Ratio(f64);

impl djogi::descriptor::DjogiSqlType for Ratio {
    const SQL_TYPE: &'static str = "DOUBLE PRECISION";
}

impl ToSql for Ratio {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError> {
        self.0.to_sql(ty, out)
    }
    fn accepts(ty: &Type) -> bool {
        <f64 as ToSql>::accepts(ty)
    }
    postgres_types::to_sql_checked!();
}

impl<'a> FromSql<'a> for Ratio {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxError> {
        f64::from_sql(ty, raw).map(Self)
    }
    fn accepts(ty: &Type) -> bool {
        <f64 as FromSql>::accepts(ty)
    }
}

#[model(table = "wire_measures", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct WireMeasure {
    #[field(cache_json)]
    pub ratio: Ratio,
    #[field(cache_json)]
    pub previous: Option<Ratio>,
}

/// JSON text keeps every bit of a finite float, and JSON has no other floats:
/// those are an error, not a different value.
#[test]
fn an_application_type_stored_as_json_is_exact() {
    let mut row = WireMeasure::default();
    let mut bits = 0x9e37_79b9_7f4a_7c15_u64;
    for _ in 0..200_000 {
        bits ^= bits << 13;
        bits ^= bits >> 7;
        bits ^= bits << 17;
        row.ratio = Ratio(f64::from_bits(bits));
        row.previous = Some(Ratio(-row.ratio.0));
        let read = wire::from_slice::<WireMeasure>(&wire::to_vec(&row).unwrap());
        if row.ratio.0.is_finite() {
            let read = read.unwrap();
            assert_eq!(read.ratio.0.to_bits(), row.ratio.0.to_bits());
            assert_eq!(read, row);
        } else {
            read.unwrap_err();
        }
    }
}

#[model(table = "wire_hidden", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct WireHidden {
    pub label: String,
    #[serde(skip)]
    #[field(cache_hidden)]
    pub secret: String,
    #[serde(serialize_with = "mask", deserialize_with = "String::deserialize")]
    #[field(cache_hidden)]
    pub card: String,
    #[serde(skip_serializing, default)]
    #[field(cache_hidden, cache_json)]
    pub notes: Option<Value>,
    #[serde(skip_deserializing)]
    pub total: i32,
    pub last: i32,
}

fn mask<S: serde::Serializer>(_: &str, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_str("****")
}

#[tokio::test]
async fn a_hidden_column_that_opts_in_is_stored() {
    let row = WireHidden {
        label: "a".into(),
        secret: "kept".into(),
        card: "4111".into(),
        notes: Some(json!([1])),
        total: 7,
        last: -1,
        ..Default::default()
    };
    assert!(serde_json::to_value(&row).unwrap().get("secret").is_none());
    assert_round_trips("hidden", row).await;
}

/// The bytes of `row` with `name` in place of the header's name and schema.
fn with_header_name(row: &WireRider, name: &str) -> Vec<u8> {
    let bytes = wire::to_vec(row).unwrap();
    let old = u16::from_le_bytes([bytes[12], bytes[13]]) as usize;
    let mut out = bytes[..12].to_vec();
    out.extend_from_slice(&u16::try_from(name.len()).unwrap().to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&bytes[14 + old..]);
    out
}

/// Entries written before the header carried a schema name only the type.
#[test]
fn an_entry_without_a_schema_is_rejected() {
    let name = std::any::type_name::<WireRider>();
    let row = WireRider::default();
    let read = |name: &str| wire::from_slice::<WireRider>(&with_header_name(&row, name));

    let schema = WireRider::SCHEMA.unwrap();
    read(&format!("{name}#{schema:016x}")).unwrap();
    for (header, found) in [
        (name.to_string(), None),
        (format!("{name}#{:016x}", schema ^ 1), Some(schema ^ 1)),
    ] {
        match read(&header).unwrap_err() {
            WireFormatError::SchemaMismatch { got, expected, .. } => {
                assert_eq!((got, expected), (found, Some(schema)));
            }
            other => panic!("{other:?}"),
        }
    }
    let other = read("another::Type").unwrap_err();
    assert!(matches!(other, WireFormatError::TypeNameMismatch { .. }));
}

/// Declares one model per variation, so only its columns differ.
macro_rules! schema_of {
    ($($columns:tt)*) => {{
        #[model(table = "wire_versions", serialize)]
        #[derive(Clone, Deserialize)]
        pub struct Version { $($columns)* }
        Version::SCHEMA.unwrap()
    }};
}

#[test]
fn any_change_to_the_stored_columns_changes_the_schema() {
    mod reordered {
        use super::*;
        #[derive(DjogiEnum, Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
        #[djogi_enum(name = "wire_level")]
        pub enum Level {
            VeryHigh,
            #[default]
            Low,
        }
    }

    let base = schema_of!(a: i32, b: Option<i32>, level: Level);
    let same = schema_of!(
         #[serde(rename = "other", skip_serializing_if = "is_zero")] a: i32,
         b: Option<i32>,
         level: Level
    );
    assert_eq!(base, same, "serde attributes do not change the stored form");

    let changed = [
        schema_of!(b: Option<i32>, a: i32, level: Level),
        schema_of!(c: i32, b: Option<i32>, level: Level),
        schema_of!(a: u32, b: Option<i32>, level: Level),
        schema_of!(a: i32, b: i32, level: Level),
        schema_of!(a: i32, b: Option<i32>, level: reordered::Level),
        schema_of!(a: i32, b: Option<i32>),
        schema_of!(#[field(cache_json)] a: i32, b: Option<i32>, level: Level ),
        schema_of!(a: Option<ForeignKey<WireRider>>),
        schema_of!(a: Option<ForeignKey<WireArrays>>),
        schema_of!(a: Option<OneToOneField<WireRider>>),
        schema_of!(a: Option<OneToOneField<WireArrays>>),
    ];
    for (at, schema) in changed.iter().enumerate() {
        assert_ne!(*schema, base, "variation {at}");
        assert!(!changed[..at].contains(schema), "variation {at}");
    }
}

fn is_zero(value: &i32) -> bool {
    *value == 0
}

#[model(table = "wire_prices", serialize)]
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct WirePrice {
    pub price: Decimal,
}

/// A `Decimal` built from other bytes would be another number.
#[test]
fn bytes_that_are_not_a_decimal_are_an_error() {
    let row = WirePrice {
        price: "-0.0000000000000000000000000001".parse().unwrap(),
        ..Default::default()
    };
    let bytes = wire::to_vec(&row).unwrap();
    let start = bytes.len() - 16;
    assert_eq!(bytes[start..start + 5], [0, 0, 28, 0x80, 1]);
    assert_eq!(wire::from_slice::<WirePrice>(&bytes).unwrap(), row);
    for (at, value) in [
        (0, 1),
        (1, 1),
        (2, 29),
        (2, 31),
        (2, 0xff),
        (3, 1),
        (3, 0x81),
        (3, 0x40),
    ] {
        let mut bytes = bytes.clone();
        bytes[start + at] = value;
        wire::from_slice::<WirePrice>(&bytes).unwrap_err();
    }
}

/// Damaged bytes are an error or another valid row, never a panic.
#[test]
fn damaged_entries_do_not_panic() {
    let bytes = wire::to_vec(&WireScalars::default()).unwrap();
    for len in 0..bytes.len() {
        wire::from_slice::<WireScalars>(&bytes[..len]).unwrap_err();
    }
    for at in 0..bytes.len() {
        for value in [0x00, 0x01, 0x7f, 0x80, 0xff] {
            let mut damaged = bytes.clone();
            damaged[at] = value;
            if let Ok(row) = wire::from_slice::<WireScalars>(&damaged) {
                let _ = row.price.to_string();
            }
        }
    }
}

#[cfg(feature = "network")]
mod network {
    use super::*;
    use djogi::{CidrAddr, MacAddr};

    #[model(table = "wire_hosts", serialize)]
    #[derive(Clone, Debug, PartialEq, Deserialize)]
    pub struct WireHost {
        pub net: Option<CidrAddr>,
        pub mac: MacAddr,
    }

    const HOST: &str = "\
        00e41e0100000000000000e41e0100000000000000010d323030313a6462383a3a2f3332\
        1130303a30313a30323a66643a66653a6666";

    #[tokio::test]
    async fn network_columns() {
        for net in ["10.0.0.0/8", "2001:db8::/32", "::/0"] {
            let (addr, prefix) = net.split_once('/').unwrap();
            let row = WireHost {
                net: Some(CidrAddr::new(addr.parse().unwrap(), prefix.parse().unwrap()).unwrap()),
                mac: MacAddr::new([0, 1, 2, 0xfd, 0xfe, 0xff]),
                ..Default::default()
            };
            if net == "2001:db8::/32" {
                assert_stored_as(&row, HOST);
            }
            assert_round_trips(net, row).await;
        }
    }
}

#[cfg(feature = "spatial")]
mod spatial {
    use super::*;
    use djogi::GeoPoint;
    use djogi::geo::{LineString, MultiPoint, MultiPolygon, Polygon};

    #[model(table = "wire_places", serialize)]
    #[derive(Clone, Debug, PartialEq, Deserialize)]
    pub struct WirePlace {
        pub point: Option<GeoPoint>,
        pub line: Option<LineString>,
        pub area: Option<Polygon>,
        pub points: Option<MultiPoint>,
        pub areas: Option<MultiPolygon>,
    }

    const PLACE: &str = "\
        00e41e0100000000000000e41e010000000000000001000000000000f83f000000000000\
        04c00104000000000000000000000000000000000000000000000000000000000000f03f\
        000000000000f03f000000000000f03f0000000000000000000000000000000001010400\
        0000000000000000000000000000000000000000000000000000000000f03f0000000000\
        00f03f000000000000f03f00000000000000000000000000000000010400000000000000\
        0000000000000000000000000000000000000000000000f03f000000000000f03f000000\
        000000f03f00000000000000000000000000000000010101040000000000000000000000\
        00000000000000000000000000000000000000f03f000000000000f03f000000000000f0\
        3f00000000000000000000000000000000";

    #[tokio::test]
    async fn spatial_columns() {
        let point = |lat, lon| GeoPoint::new(lat, lon).unwrap();
        let ring = [
            point(0.0, 0.0),
            point(0.0, 1.0),
            point(1.0, 1.0),
            point(0.0, 0.0),
        ];
        let area: Polygon = serde_json::from_value(json!([ring])).unwrap();
        let row = WirePlace {
            point: Some(point(1.5, -2.5)),
            line: Some(serde_json::from_value(json!(ring)).unwrap()),
            points: Some(serde_json::from_value(json!(ring)).unwrap()),
            areas: Some(serde_json::from_value(json!([area])).unwrap()),
            area: Some(area),
            ..Default::default()
        };
        assert_stored_as(&row, PLACE);
        assert_round_trips("place", row).await;
    }
}
