//! `LineString` — an ordered sequence of two or more `GeoPoint` values.
//! Stored as `GEOGRAPHY(LineString, 4326)` in Postgres. The type enforces
//! a minimum of two points at construction time; deserialization re-validates.
//! # Wire format
//! EWKB layout (little-endian, SRID 4326):
//! ```text
//! Offset  Size  Content
//!      0     1  Endianness marker: 0x01 (little-endian)
//!      1     4  Geometry type word: 0x20000002 (LineString | SRID flag), LE
//!      5     4  SRID 4326, LE  → [0xE6, 0x10, 0x00, 0x00]
//!      9     4  Number of points (u32 LE)
//!     13  16*n  Points: lon f64 LE, lat f64 LE (16 bytes each)
//! ```

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::geo::{GeoError, GeoPoint, ewkb};

/// An ordered sequence of at least 2 `GeoPoint` values.
/// Stored as `GEOGRAPHY(LineString, 4326)` in Postgres.
/// # Invariant
/// `points.len() >= 2`. The constructor enforces this; deserialization
/// re-validates so a value in memory always satisfies the constraint.
/// # Display
/// `Display` emits `LINESTRING(<lon> <lat>, ...)` per the OGC WKT convention
/// (longitude first within each coordinate pair).
/// # Serde
/// Serializes as a JSON array of `{"lat": f64, "lon": f64}` objects
/// the same shape that `GeoPoint` serializes to. Deserialization validates
/// via `LineString::new`, so a list with fewer than two valid points yields a
/// `serde` error.
#[derive(Debug, Clone, PartialEq)]
pub struct LineString {
    pub(crate) points: Vec<GeoPoint>,
}

impl LineString {
    /// Construct a `LineString` from a slice of points.
    /// Returns `Err(GeoError::InvalidLineString)` if fewer than 2 points are
    /// supplied. Each `GeoPoint` is assumed to be valid (already constructed
    /// via `GeoPoint::new`).
    pub fn new(points: &[GeoPoint]) -> Result<Self, GeoError> {
        Self::check_point_count(points.len())?;
        Ok(Self {
            points: points.to_vec(),
        })
    }

    /// Build a `LineString` that takes ownership of `points` instead of copying a
    /// slice. It applies exactly the validation [`LineString::new`] does, so the two
    /// cannot disagree about what a valid `LineString` is. The EWKB decoder uses it
    /// to keep the storage it reserved for the points rather than allocate a second
    /// copy outside that fallible reservation.
    pub(crate) fn from_points(points: Vec<GeoPoint>) -> Result<Self, GeoError> {
        Self::check_point_count(points.len())?;
        Ok(Self { points })
    }

    /// The minimum-point rule, shared by every constructor.
    fn check_point_count(len: usize) -> Result<(), GeoError> {
        if len < 2 {
            return Err(GeoError::InvalidLineString { got: len, need: 2 });
        }
        Ok(())
    }

    /// Return a slice over the constituent points.
    pub fn points(&self) -> &[GeoPoint] {
        &self.points
    }

    /// Encode this `LineString` as an EWKB buffer for `GEOGRAPHY(LineString, 4326)`.
    pub fn to_ewkb_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(ewkb::linestring_byte_len(self));
        ewkb::encode_linestring_into(self, &mut buf);
        buf
    }

    /// Decode an EWKB buffer into a `LineString`.
    ///
    /// # Errors
    ///
    /// Returns [`GeoError::MalformedEwkb`] when the buffer is truncated, is not
    /// little-endian, carries a different geometry type, contains an invalid
    /// coordinate or an invalid decoded geometry, or declares more elements than
    /// the remaining bytes can hold. Each declared count is checked against the
    /// remaining input before storage for its elements is reserved, so memory
    /// use stays proportional to the input size. Returns
    /// [`GeoError::UnexpectedSrid`] when the SRID is not 4326.
    ///
    /// Only two-dimensional values are accepted: a geometry with Z or M ordinates
    /// carries a different type word and is rejected as a different geometry type.
    /// Fewer than two points, an empty `LineString` included, fails the same
    /// validation as [`LineString::new`], so an empty geography is an error rather
    /// than an empty value.
    pub fn from_ewkb_bytes(bytes: &[u8]) -> Result<Self, GeoError> {
        ewkb::decode_linestring(bytes)
    }
}

// ── Display (WKT) ─────────────────────────────────────────────────────────────

impl fmt::Display for LineString {
    /// Emit `LINESTRING(<lon> <lat>, <lon> <lat>, ...)` per OGC WKT.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LINESTRING(")?;
        for (i, p) in self.points.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{} {}", p.lon, p.lat)?;
        }
        f.write_str(")")
    }
}

// ── Serde: Serialize as bare array, Deserialize with validation ───────────────

impl Serialize for LineString {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.points.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for LineString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let points: Vec<GeoPoint> = Vec::deserialize(deserializer)?;
        LineString::new(&points).map_err(serde::de::Error::custom)
    }
}

// ── postgres_types codec (macro-generated) ───────────────────────────────────

crate::geo::impl_geography_codec!(LineString, ewkb::encode_linestring_into);

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "spatial"))]
mod tests {
    use super::*;
    use crate::geo::GeoError;

    fn p(lat: f64, lon: f64) -> GeoPoint {
        GeoPoint::new(lat, lon).unwrap()
    }

    #[test]
    fn new_with_zero_points_errors() {
        assert!(matches!(
            LineString::new(&[]),
            Err(GeoError::InvalidLineString { got: 0, need: 2 })
        ));
    }

    #[test]
    fn new_with_one_point_errors() {
        assert!(matches!(
            LineString::new(&[p(0.0, 0.0)]),
            Err(GeoError::InvalidLineString { got: 1, need: 2 })
        ));
    }

    #[test]
    fn new_with_two_points_succeeds() {
        let ls = LineString::new(&[p(0.0, 0.0), p(1.0, 1.0)]).unwrap();
        assert_eq!(ls.points().len(), 2);
    }

    #[test]
    fn new_with_many_points_succeeds() {
        let pts: Vec<GeoPoint> = (0..5).map(|i| p(i as f64, i as f64)).collect();
        let ls = LineString::new(&pts).unwrap();
        assert_eq!(ls.points().len(), 5);
    }

    #[test]
    fn ewkb_round_trip() {
        let ls = LineString::new(&[p(37.7749, -122.4194), p(40.7128, -74.0060)]).unwrap();
        let bytes = ls.to_ewkb_bytes();
        let decoded = LineString::from_ewkb_bytes(&bytes).unwrap();
        assert_eq!(decoded.points().len(), ls.points().len());
        for (a, b) in ls.points().iter().zip(decoded.points().iter()) {
            assert!((a.lat - b.lat).abs() < 1e-9);
            assert!((a.lon - b.lon).abs() < 1e-9);
        }
    }

    #[test]
    fn display_matches_wkt() {
        let ls = LineString::new(&[p(0.0, 0.0), p(0.0, 1.0)]).unwrap();
        assert_eq!(format!("{ls}"), "LINESTRING(0 0, 1 0)");
    }

    #[test]
    fn serde_json_round_trip() {
        let original = LineString::new(&[p(37.7749, -122.4194), p(40.7128, -74.0060)]).unwrap();
        let json = serde_json::to_string(&original).unwrap();
        let decoded: LineString = serde_json::from_str(&json).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn serde_json_rejects_single_point() {
        // Build a JSON array with one valid GeoPoint.
        let json = r#"[{"lat":0.0,"lon":0.0}]"#;
        assert!(serde_json::from_str::<LineString>(json).is_err());
    }

    #[test]
    fn to_sql_writes_ewkb_bytes() {
        use bytes::BytesMut;
        use postgres_types::{ToSql, Type};

        let ls = LineString::new(&[p(51.5074, -0.1278), p(48.8566, 2.3522)]).unwrap();
        let expected = ls.to_ewkb_bytes();
        let mut out = BytesMut::new();
        ls.to_sql(&Type::BYTEA, &mut out).unwrap();
        assert_eq!(out.as_ref(), expected.as_slice());
    }

    #[test]
    fn from_ewkb_bytes_rejects_oversized_count() {
        use postgres_types::{FromSql, Type};

        // A valid encoding cut down to its 9-byte header and 4-byte point count, with
        // the count replaced by the largest `u32` and no point bytes after it.
        let mut bytes = LineString::new(&[p(0.0, 0.0), p(1.0, 1.0)])
            .unwrap()
            .to_ewkb_bytes();
        bytes.truncate(13);
        bytes[9..13].copy_from_slice(&u32::MAX.to_le_bytes());

        assert!(matches!(
            LineString::from_ewkb_bytes(&bytes),
            Err(GeoError::MalformedEwkb(_))
        ));
        // The `FromSql` codec shares the decoder, so values read from a `geography`
        // column get the same check.
        assert!(<LineString as FromSql>::from_sql(&Type::BYTEA, &bytes).is_err());
    }

    #[test]
    fn from_points_takes_ownership_without_copying() {
        let mut points = Vec::with_capacity(8);
        points.extend([p(0.0, 0.0), p(1.0, 1.0), p(2.0, 2.0)]);
        let address = points.as_ptr();

        let ls = LineString::from_points(points).unwrap();

        assert_eq!(ls.points.as_ptr(), address, "the vector must be moved");
        assert_eq!(ls.points.capacity(), 8, "its capacity must be untouched");
        assert_eq!(ls.points().len(), 3);
    }

    #[test]
    fn from_points_applies_the_validation_of_new() {
        for len in 0..4 {
            let points: Vec<GeoPoint> = (0..len).map(|i| p(f64::from(i), 0.0)).collect();
            match (LineString::new(&points), LineString::from_points(points)) {
                (Ok(by_slice), Ok(by_vec)) => assert_eq!(by_slice, by_vec),
                (Err(by_slice), Err(by_vec)) => {
                    assert_eq!(by_slice.to_string(), by_vec.to_string());
                }
                (by_slice, by_vec) => {
                    panic!("constructors disagree for {len} point(s): {by_slice:?} vs {by_vec:?}")
                }
            }
        }
    }
}
