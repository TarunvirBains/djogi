// The JSON that column types write and read, in the outbox and in HTTP
// responses.

use djogi::fts::TsVector;
use djogi::jsonb::MirJzSON;
use djogi::prelude::*;
use serde_json::json;

/// The JSON form of the interval and range types, which the outbox and HTTP
/// responses also use.
#[test]
fn json_form_of_intervals_and_ranges() {
    assert_eq!(
        serde_json::to_value(Interval::new(1, -2, 3)).unwrap(),
        json!({"months": 1, "days": -2, "microseconds": 3})
    );
    let range = Range::new(RangeBound::Inclusive(1), RangeBound::Unbounded);
    let form = json!({"lower": {"inclusive": 1}, "upper": "unbounded", "empty": false});
    assert_eq!(serde_json::to_value(range).unwrap(), form);
    assert_eq!(serde_json::from_value::<Range<i32>>(form).unwrap(), range);
    // An empty range has no bounds, whatever the input says.
    let form = json!({"lower": {"exclusive": 1}, "upper": "unbounded", "empty": true});
    assert_eq!(
        serde_json::from_value::<Range<i32>>(form).unwrap(),
        Range::empty()
    );
}

#[test]
fn search_vectors_round_trip_as_text() {
    let vector = TsVector("'cat':1A 'sat':2".into());
    let form = json!("'cat':1A 'sat':2");
    assert_eq!(serde_json::to_value(&vector).unwrap(), form);
    assert_eq!(serde_json::from_value::<TsVector>(form).unwrap(), vector);
}

#[test]
fn an_unstructured_document_round_trips() {
    // `MirJzSON` has no `PartialEq`; compare the documents.
    let doc = MirJzSON::try_from(json!({"a": [1, -2, 0.5, null]})).unwrap();
    let text = serde_json::to_string(&doc).unwrap();
    assert_eq!(text, r#"{"a":[1,-2,0.5,null]}"#);
    let read: MirJzSON = serde_json::from_str(&text).unwrap();
    assert_eq!(read.as_jsahibon(), doc.as_jsahibon());
}

#[cfg(feature = "network")]
#[test]
fn network_addresses_are_text() {
    use djogi::{CidrAddr, MacAddr};

    for net in ["10.0.0.0/8", "2001:db8::/32", "::/0"] {
        let (addr, prefix) = net.split_once('/').unwrap();
        let value = CidrAddr::new(addr.parse().unwrap(), prefix.parse().unwrap()).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), json!(net));
        assert_eq!(
            serde_json::from_value::<CidrAddr>(json!(net)).unwrap(),
            value
        );
    }
    // Bits outside the prefix, and a missing prefix.
    for invalid in ["10.0.0.1/8", "10.0.0.0", "10.0.0.0/33"] {
        serde_json::from_value::<CidrAddr>(json!(invalid)).unwrap_err();
    }
    let mac = MacAddr::new([0, 1, 2, 0xfd, 0xfe, 0xff]);
    assert_eq!(
        serde_json::to_value(mac).unwrap(),
        json!("00:01:02:fd:fe:ff")
    );
    assert_eq!(
        serde_json::from_value::<MacAddr>(json!("00:01:02:fd:fe:ff")).unwrap(),
        mac
    );
}
