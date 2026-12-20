//! EWKB encode and decode helpers for all Djogi geography types.
//! # Point wire format (25 bytes)
//! ```text
//! Offset  Size  Content
//!      0     1  Endianness marker: 0x01 (little-endian)
//!      1     4  Geometry type word: 0x20000001 (Point | SRID flag), LE
//!      5     4  SRID 4326, LE  → [0xE6, 0x10, 0x00, 0x00]
//!      9     8  X (longitude), f64 LE
//!     17     8  Y (latitude),  f64 LE
//! ```
//! # LineString wire format
//! `[endian(1), type_word 0x20000002 LE(4), srid(4), num_points u32 LE(4), points(16*n)]`
//! # Polygon wire format
//! `[endian(1), type_word 0x20000003 LE(4), srid(4), num_rings u32 LE(4), rings...]`
//! Each ring: `[num_points u32 LE(4), points(16*n)]`.
//! This module depends only on `bytes::BufMut` (for the `*_into` encoders
//! that write directly into the `tokio_postgres` bind buffer) and `std`.
//! It does not pull in `postgres_types`, `serde`, or any higher-level
//! database adapter.
//!
//! # Untrusted input
//! The decoders accept buffers they did not produce, such as bytes read back from
//! a database column or received over a network. Each element count a buffer
//! declares is checked against the bytes that remain before storage for those
//! elements is reserved, and the reservation itself is fallible. A hostile length
//! header is therefore reported as [`GeoError::MalformedEwkb`] instead of
//! panicking or aborting the process, and memory use stays proportional to the
//! size of the input rather than to the counts it claims.
//!
//! Only little-endian, two-dimensional EWKB with SRID 4326 is accepted. A type
//! word carrying a Z or M flag is a different geometry type, and a count of zero
//! reaches the geometry's own non-empty validation instead of producing an
//! empty value.

use bytes::BufMut;

use crate::geo::GeoError;

// ── shared constants ──────────────────────────────────────────────────────────

/// Total byte length of an EWKB-encoded 2-D point with SRID.
pub(crate) const EWKB_LEN: usize = 25;

/// Endianness marker byte (little-endian).
const ENDIAN_BYTE: u8 = 0x01;

/// SRID 4326 (WGS-84) encoded as 4 little-endian bytes.
const SRID_BYTES: [u8; 4] = [0xE6, 0x10, 0x00, 0x00];

/// The SRID value in integer form, for use in validation and error messages.
const SRID_4326: u32 = 4326;

// ── type words (with SRID flag 0x20000000) ────────────────────────────────────

/// Point | SRID_FLAG → `0x20000001` LE.
const TYPE_BYTES: [u8; 4] = [0x01, 0x00, 0x00, 0x20];
/// LineString | SRID_FLAG → `0x20000002` LE.
const TYPE_LINESTRING: [u8; 4] = [0x02, 0x00, 0x00, 0x20];
/// Polygon | SRID_FLAG → `0x20000003` LE.
const TYPE_POLYGON: [u8; 4] = [0x03, 0x00, 0x00, 0x20];
/// MultiPoint | SRID_FLAG → `0x20000004` LE.
const TYPE_MULTIPOINT: [u8; 4] = [0x04, 0x00, 0x00, 0x20];
/// MultiLineString | SRID_FLAG → `0x20000005` LE.
const TYPE_MULTILINESTRING: [u8; 4] = [0x05, 0x00, 0x00, 0x20];
/// MultiPolygon | SRID_FLAG → `0x20000006` LE.
const TYPE_MULTIPOLYGON: [u8; 4] = [0x06, 0x00, 0x00, 0x20];

// ── sub-geometry type words (no SRID flag — used inside Multi* envelopes) ────

/// Point base type word (no SRID flag) → `0x00000001` LE. Used by every
/// headerless sub-point inside a `MultiPoint` envelope.
const SUBTYPE_POINT: [u8; 4] = [0x01, 0x00, 0x00, 0x00];
/// LineString base type word (no SRID flag) → `0x00000002` LE. Used by every
/// headerless sub-linestring inside a `MultiLineString` envelope.
const SUBTYPE_LINESTRING: [u8; 4] = [0x02, 0x00, 0x00, 0x00];
/// Polygon base type word (no SRID flag) → `0x00000003` LE. Used by every
/// headerless sub-polygon inside a `MultiPolygon` envelope.
const SUBTYPE_POLYGON: [u8; 4] = [0x03, 0x00, 0x00, 0x00];

// ── minimum wire sizes of counted elements ────────────────────────────────────
//
// `read_count` multiplies a declared count by one of these to decide whether the
// remaining input can possibly hold that many elements. Each is the smallest
// number of bytes one element can occupy on the wire; an over-large value would
// reject valid input, so they are pinned against the encoders in the tests.
//
// The bound limits storage to a multiple of the input size, not to the input size
// itself: a ring is 4 bytes on the wire but a `Vec` header in memory (24 bytes on
// 64-bit targets), so a buffer of nothing but empty rings reserves several times its
// own length. Raising `RING_MIN_BYTES` to the size of a valid ring would tighten that,
// but would tie wire-level checks to polygon rules and change the error for such rings.

/// Wire size of one coordinate pair (two little-endian `f64` values).
const COORD_PAIR_BYTES: u64 = 16;
/// Smallest wire size of a polygon ring: its `u32` point count.
const RING_MIN_BYTES: u64 = 4;
/// Wire size of a headerless `MultiPoint` member: endian byte, type word, coordinate pair.
const MULTIPOINT_MEMBER_BYTES: u64 = 21;
/// Smallest wire size of a headerless `MultiLineString` member: endian byte, type word, `u32` point count.
const LINESTRING_MEMBER_MIN_BYTES: u64 = 9;
/// Smallest wire size of a headerless `MultiPolygon` member: endian byte, type word, `u32` ring count.
const POLYGON_MEMBER_MIN_BYTES: u64 = 9;

// ── EWKB header helpers ───────────────────────────────────────────────────────

/// Write the standard outer EWKB header: endian byte + type word + SRID bytes.
fn push_outer_header<B: BufMut + ?Sized>(buf: &mut B, type_bytes: [u8; 4]) {
    buf.put_u8(ENDIAN_BYTE);
    buf.put_slice(&type_bytes);
    buf.put_slice(&SRID_BYTES);
}

/// Validate the outer EWKB header and return the byte offset just after the
/// SRID (i.e., the first byte of payload after the 9-byte header).
/// Checks: endian byte, type word, SRID 4326.
fn read_outer_header(bytes: &[u8], expected_type: [u8; 4]) -> Result<usize, GeoError> {
    if bytes.len() < 9 {
        return Err(GeoError::MalformedEwkb(format!(
            "buffer too short: {} bytes (need at least 9 for EWKB header)",
            bytes.len()
        )));
    }
    if bytes[0] != ENDIAN_BYTE {
        return Err(GeoError::MalformedEwkb(format!(
            "expected little-endian marker 0x01, got 0x{:02X}",
            bytes[0]
        )));
    }
    if bytes[1..5] != expected_type {
        return Err(GeoError::MalformedEwkb(format!(
            "unexpected geometry type bytes {:?}, expected {:?}",
            &bytes[1..5],
            expected_type
        )));
    }
    let srid = u32::from_le_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]);
    if srid != SRID_4326 {
        return Err(GeoError::UnexpectedSrid(srid));
    }
    Ok(9)
}

/// Read a `u32` from `bytes[pos..pos+4]` (little-endian).
fn read_u32(bytes: &[u8], pos: usize) -> Result<u32, GeoError> {
    if pos + 4 > bytes.len() {
        return Err(GeoError::MalformedEwkb(format!(
            "buffer too short to read u32 at offset {pos}: only {} bytes total",
            bytes.len()
        )));
    }
    Ok(u32::from_le_bytes([
        bytes[pos],
        bytes[pos + 1],
        bytes[pos + 2],
        bytes[pos + 3],
    ]))
}

/// Read an `f64` from `bytes[pos..pos+8]` (little-endian).
fn read_f64(bytes: &[u8], pos: usize) -> Result<f64, GeoError> {
    if pos + 8 > bytes.len() {
        return Err(GeoError::MalformedEwkb(format!(
            "buffer too short to read f64 at offset {pos}: only {} bytes total",
            bytes.len()
        )));
    }
    Ok(f64::from_le_bytes(
        bytes[pos..pos + 8]
            .try_into()
            .expect("slice is exactly 8 bytes"),
    ))
}

/// Read a little-endian `u32` element count at `pos` and check that the bytes
/// after it can hold that many elements of at least `min_elem_bytes` each.
///
/// Returns `(count, offset_after_count)`. A count that passes is bounded by the
/// input length; reserve storage for it with [`reserve_exact`], which also
/// reports allocation failure instead of panicking or aborting.
fn read_count(
    bytes: &[u8],
    pos: usize,
    min_elem_bytes: u64,
    what: &str,
) -> Result<(usize, usize), GeoError> {
    debug_assert!(
        min_elem_bytes > 0,
        "a zero element size would disable the bound"
    );
    let declared = read_u32(bytes, pos)?;
    let body = pos + 4;
    let remaining = u64::try_from(bytes.len().saturating_sub(body)).unwrap_or(u64::MAX);
    // `u32::MAX * 21` fits in `u64`, so the product cannot overflow even where `usize` is 32 bits.
    let needed = u64::from(declared) * min_elem_bytes;
    if needed > remaining {
        return Err(GeoError::MalformedEwkb(format!(
            "{what} count {declared} needs at least {needed} bytes but only {remaining} remain after offset {body}"
        )));
    }
    // `declared <= needed <= remaining`, so the conversion cannot fail on any supported target.
    let count = usize::try_from(declared).map_err(|_| {
        GeoError::MalformedEwkb(format!("{what} count {declared} does not fit in usize"))
    })?;
    Ok((count, body))
}

/// Reserve room for exactly `count` elements, reporting an unrepresentable or
/// unsatisfiable reservation as an error instead of panicking or aborting.
fn reserve_exact<T>(count: usize, what: &str) -> Result<Vec<T>, GeoError> {
    let mut v = Vec::new();
    v.try_reserve_exact(count).map_err(|e| {
        GeoError::MalformedEwkb(format!("{what} count {count} cannot be reserved: {e}"))
    })?;
    Ok(v)
}

/// Guard helper used by all EWKB encode functions to convert a Rust `Vec::len()`
/// count to the `u32` required by the Postgres EWKB wire format.
///
/// Panics if `n` exceeds `u32::MAX` (4,294,967,295), which would require encoding
/// a geometry with more than 4 billion elements — not achievable in any practical
/// deployment, but guarded to prevent silent truncation.
pub(crate) fn encode_count_u32(n: usize, kind: &str) -> u32 {
    u32::try_from(n).unwrap_or_else(|_| panic!("{kind} {n} overflows u32 wire limit"))
}

/// Write 16 bytes for a single coordinate pair `(lon, lat)`.
fn push_coord_pair<B: BufMut + ?Sized>(buf: &mut B, lon: f64, lat: f64) {
    buf.put_slice(&lon.to_le_bytes());
    buf.put_slice(&lat.to_le_bytes());
}

/// Read a coordinate pair at `pos`, returning `(lon, lat, next_pos)`.
fn read_coord_pair(bytes: &[u8], pos: usize) -> Result<(f64, f64, usize), GeoError> {
    let lon = read_f64(bytes, pos)?;
    let lat = read_f64(bytes, pos + 8)?;
    Ok((lon, lat, pos + 16))
}

// ── GeoPoint codec ────────────────────────────────────────────────────────────

/// Encode a `GeoPoint` as a 25-byte EWKB representation directly into `buf`.
/// The caller is responsible for supplying valid, finite coordinates.
/// This function does not re-validate coordinate ranges — that is
/// [`GeoPoint::new`](super::GeoPoint::new)'s responsibility.
/// Writes into any `BufMut` (e.g. `Vec<u8>` for the convenience wrapper,
/// `BytesMut` for the `ToSql` codec path) to avoid the intermediate
/// allocation a `Vec<u8>`-returning encoder would force.
pub(crate) fn encode_point_into<B: BufMut + ?Sized>(p: &super::GeoPoint, buf: &mut B) {
    push_outer_header(buf, TYPE_BYTES);
    push_coord_pair(buf, p.lon, p.lat);
}

/// Decode a 25-byte EWKB buffer into `(lon, lat)`.
/// Validation is applied at every fixed position:
/// - Buffer must be exactly 25 bytes.
/// - Byte 0 must be `0x01` (little-endian marker).
/// - Bytes 1..5 must equal the Point-with-SRID type word `[0x01, 0x00, 0x00, 0x20]`.
/// - Bytes 5..9 must encode SRID 4326; if the SRID parses but is not 4326,
///   `GeoError::UnexpectedSrid` carries the actual integer value so callers
///   can produce a meaningful message.
/// - Bytes 9..17 are the X (longitude) `f64`.
/// - Bytes 17..25 are the Y (latitude) `f64`.
pub(crate) fn decode_point(bytes: &[u8]) -> Result<(f64, f64), GeoError> {
    if bytes.len() != EWKB_LEN {
        return Err(GeoError::MalformedEwkb(format!(
            "expected {} bytes, got {}",
            EWKB_LEN,
            bytes.len()
        )));
    }
    let pos = read_outer_header(bytes, TYPE_BYTES)?;
    let (lon, lat, _) = read_coord_pair(bytes, pos)?;
    Ok((lon, lat))
}

// ── LineString codec ──────────────────────────────────────────────────────────

/// Encode a `LineString` as `GEOGRAPHY(LineString, 4326)` EWKB into `buf`.
pub(crate) fn encode_linestring_into<B: BufMut + ?Sized>(ls: &super::LineString, buf: &mut B) {
    let n = ls.points.len();
    push_outer_header(buf, TYPE_LINESTRING);
    let count = encode_count_u32(n, "LineString::encode: point count");
    buf.put_slice(&count.to_le_bytes());
    for p in &ls.points {
        push_coord_pair(buf, p.lon, p.lat);
    }
}

/// Compute the exact EWKB byte length for a `LineString` so wrappers can
/// pre-size their backing buffer.
pub(crate) fn linestring_byte_len(ls: &super::LineString) -> usize {
    9 + 4 + 16 * ls.points.len()
}

/// Decode an EWKB buffer into a `LineString`.
pub(crate) fn decode_linestring(bytes: &[u8]) -> Result<super::LineString, GeoError> {
    let pos = read_outer_header(bytes, TYPE_LINESTRING)?;
    let (n, mut pos) = read_count(bytes, pos, COORD_PAIR_BYTES, "LineString point")?;
    let mut points = reserve_exact(n, "LineString point")?;
    for _ in 0..n {
        let (lon, lat, next) = read_coord_pair(bytes, pos)?;
        let p = super::GeoPoint::new(lat, lon).map_err(|e| {
            GeoError::MalformedEwkb(format!("invalid coordinate in LineString EWKB: {e}"))
        })?;
        points.push(p);
        pos = next;
    }
    super::LineString::from_points(points)
        .map_err(|e| GeoError::MalformedEwkb(format!("decoded LineString failed validation: {e}")))
}

// ── Polygon codec ─────────────────────────────────────────────────────────────

/// Encode a `Polygon` as `GEOGRAPHY(Polygon, 4326)` EWKB into `buf`.
pub(crate) fn encode_polygon_into<B: BufMut + ?Sized>(poly: &super::Polygon, buf: &mut B) {
    push_outer_header(buf, TYPE_POLYGON);
    let ring_n = encode_count_u32(poly.rings.len(), "Polygon::encode: ring count");
    buf.put_slice(&ring_n.to_le_bytes());
    for ring in &poly.rings {
        let pt_n = encode_count_u32(ring.len(), "Polygon::encode: point count");
        buf.put_slice(&pt_n.to_le_bytes());
        for p in ring {
            push_coord_pair(buf, p.lon, p.lat);
        }
    }
}

/// Compute the exact EWKB byte length for a `Polygon`.
pub(crate) fn polygon_byte_len(poly: &super::Polygon) -> usize {
    let point_count: usize = poly.rings.iter().map(|r| r.len()).sum();
    9 + 4 + poly.rings.len() * 4 + point_count * 16
}

/// Decode an EWKB buffer into a `Polygon`.
pub(crate) fn decode_polygon(bytes: &[u8]) -> Result<super::Polygon, GeoError> {
    let pos = read_outer_header(bytes, TYPE_POLYGON)?;
    let (poly, _) = decode_polygon_body(bytes, pos, "Polygon EWKB")?;
    Ok(poly)
}

/// Decode the `[ring_count, rings...]` body of a polygon, starting at `pos`
/// (which points to the first byte of `ring_count`). Returns the decoded
/// `Polygon` and the byte offset immediately after it.
/// `err_label` names the enclosing geometry for error messages so a malformed
/// `MultiPolygon` sub-polygon and a malformed top-level `Polygon` produce
/// distinguishable diagnostics.
fn decode_polygon_body(
    bytes: &[u8],
    pos: usize,
    err_label: &str,
) -> Result<(super::Polygon, usize), GeoError> {
    let (ring_count, mut pos) = read_count(bytes, pos, RING_MIN_BYTES, "polygon ring")?;
    let mut rings: Vec<Vec<super::GeoPoint>> = reserve_exact(ring_count, "polygon ring")?;
    for _ in 0..ring_count {
        let (n, after_count) = read_count(bytes, pos, COORD_PAIR_BYTES, "polygon ring point")?;
        pos = after_count;
        let mut ring = reserve_exact(n, "polygon ring point")?;
        for _ in 0..n {
            let (lon, lat, next) = read_coord_pair(bytes, pos)?;
            let p = super::GeoPoint::new(lat, lon).map_err(|e| {
                GeoError::MalformedEwkb(format!("invalid coordinate in {err_label}: {e}"))
            })?;
            ring.push(p);
            pos = next;
        }
        rings.push(ring);
    }
    let poly = super::Polygon::from_rings(rings).map_err(|e| {
        GeoError::MalformedEwkb(format!("decoded {err_label} failed validation: {e}"))
    })?;
    Ok((poly, pos))
}

// ── MultiPoint codec ──────────────────────────────────────────────────────────

/// Encode a `MultiPoint` as an EWKB buffer for `GEOGRAPHY(MultiPoint, 4326)`.
/// Each sub-point is encoded as a headerless EWKB point:
/// `[endian_byte(1), point_type_no_srid(4), lon_f64_LE(8), lat_f64_LE(8)]`
/// 21 bytes per sub-point. The SRID is carried only by the outer envelope.
pub(crate) fn encode_multipoint_into<B: BufMut + ?Sized>(mp: &super::MultiPoint, buf: &mut B) {
    push_outer_header(buf, TYPE_MULTIPOINT);
    let count = encode_count_u32(mp.points.len(), "MultiPoint::encode: point count");
    buf.put_slice(&count.to_le_bytes());
    for p in &mp.points {
        buf.put_u8(ENDIAN_BYTE);
        buf.put_slice(&SUBTYPE_POINT);
        push_coord_pair(buf, p.lon, p.lat);
    }
}

/// Compute the exact EWKB byte length for a `MultiPoint` (each sub-point is
/// 21 bytes: endian(1) + type word(4) + lon(8) + lat(8); the SRID lives in
/// the outer envelope only).
pub(crate) fn multipoint_byte_len(mp: &super::MultiPoint) -> usize {
    9 + 4 + 21 * mp.points.len()
}

/// Decode an EWKB buffer into a `MultiPoint`.
pub(crate) fn decode_multipoint(bytes: &[u8]) -> Result<super::MultiPoint, GeoError> {
    let pos = read_outer_header(bytes, TYPE_MULTIPOINT)?;
    let (n, mut pos) = read_count(bytes, pos, MULTIPOINT_MEMBER_BYTES, "MultiPoint point")?;
    let mut points = reserve_exact(n, "MultiPoint point")?;
    for i in 0..n {
        // Each sub-point: endian(1) + type_word(4) + lon(8) + lat(8) = 21 bytes.
        if pos + 21 > bytes.len() {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiPoint sub-point {i} truncated at offset {pos}"
            )));
        }
        if bytes[pos] != ENDIAN_BYTE {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiPoint sub-point {i}: expected little-endian marker, got 0x{:02X}",
                bytes[pos]
            )));
        }
        if bytes[pos + 1..pos + 5] != SUBTYPE_POINT {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiPoint sub-point {i}: unexpected type word {:?}",
                &bytes[pos + 1..pos + 5]
            )));
        }
        pos += 5;
        let (lon, lat, next) = read_coord_pair(bytes, pos)?;
        let p = super::GeoPoint::new(lat, lon).map_err(|e| {
            GeoError::MalformedEwkb(format!(
                "invalid coordinate in MultiPoint sub-point {i}: {e}"
            ))
        })?;
        points.push(p);
        pos = next;
    }
    super::MultiPoint::from_points(points)
        .map_err(|e| GeoError::MalformedEwkb(format!("decoded MultiPoint failed validation: {e}")))
}

// ── MultiLineString codec ─────────────────────────────────────────────────────

/// Encode a `MultiLineString` as an EWKB buffer for
/// `GEOGRAPHY(MultiLineString, 4326)`.
/// Each sub-linestring is encoded as a headerless EWKB linestring:
/// `[endian_byte(1), ls_type_no_srid(4), point_count(4), points...]`
/// 9 bytes of header + 16 bytes per coord pair. The SRID is carried only by
/// the outer envelope.
pub(crate) fn encode_multilinestring_into<B: BufMut + ?Sized>(
    mls: &super::MultiLineString,
    buf: &mut B,
) {
    push_outer_header(buf, TYPE_MULTILINESTRING);
    let line_n = encode_count_u32(mls.lines.len(), "MultiLineString::encode: line count");
    buf.put_slice(&line_n.to_le_bytes());
    for ls in &mls.lines {
        buf.put_u8(ENDIAN_BYTE);
        buf.put_slice(&SUBTYPE_LINESTRING);
        let pt_n = encode_count_u32(ls.points.len(), "MultiLineString::encode: point count");
        buf.put_slice(&pt_n.to_le_bytes());
        for p in &ls.points {
            push_coord_pair(buf, p.lon, p.lat);
        }
    }
}

/// Compute the exact EWKB byte length for a `MultiLineString`. Each
/// sub-linestring header is 9 bytes (endian + type word + point count, no SRID).
pub(crate) fn multilinestring_byte_len(mls: &super::MultiLineString) -> usize {
    let mut len = 9 + 4;
    for ls in &mls.lines {
        len += 5 + 4 + ls.points.len() * 16;
    }
    len
}

/// Decode an EWKB buffer into a `MultiLineString`.
pub(crate) fn decode_multilinestring(bytes: &[u8]) -> Result<super::MultiLineString, GeoError> {
    let pos = read_outer_header(bytes, TYPE_MULTILINESTRING)?;
    let (line_count, mut pos) = read_count(
        bytes,
        pos,
        LINESTRING_MEMBER_MIN_BYTES,
        "MultiLineString line",
    )?;
    let mut lines = reserve_exact(line_count, "MultiLineString line")?;
    for li in 0..line_count {
        // Sub-linestring header: endian(1) + type_word(4) = 5 bytes.
        if pos + 5 > bytes.len() {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiLineString sub-linestring {li} header truncated at offset {pos}"
            )));
        }
        if bytes[pos] != ENDIAN_BYTE {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiLineString sub-linestring {li}: expected little-endian marker, got 0x{:02X}",
                bytes[pos]
            )));
        }
        if bytes[pos + 1..pos + 5] != SUBTYPE_LINESTRING {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiLineString sub-linestring {li}: unexpected type word {:?}",
                &bytes[pos + 1..pos + 5]
            )));
        }
        pos += 5;
        // Point count + coords for this sub-linestring.
        let (n, after_count) = read_count(bytes, pos, COORD_PAIR_BYTES, "MultiLineString point")?;
        pos = after_count;
        let mut points = reserve_exact(n, "MultiLineString point")?;
        for pi in 0..n {
            let (lon, lat, next) = read_coord_pair(bytes, pos)?;
            let p = super::GeoPoint::new(lat, lon).map_err(|e| {
                GeoError::MalformedEwkb(format!(
                    "invalid coordinate in MultiLineString sub-linestring {li} point {pi}: {e}"
                ))
            })?;
            points.push(p);
            pos = next;
        }
        let ls = super::LineString::from_points(points).map_err(|e| {
            GeoError::MalformedEwkb(format!(
                "MultiLineString sub-linestring {li} failed validation: {e}"
            ))
        })?;
        lines.push(ls);
    }
    super::MultiLineString::new(lines).map_err(|e| {
        GeoError::MalformedEwkb(format!("decoded MultiLineString failed validation: {e}"))
    })
}

// ── MultiPolygon codec ────────────────────────────────────────────────────────

/// Encode a `MultiPolygon` as an EWKB buffer for `GEOGRAPHY(MultiPolygon, 4326)`.
/// Each sub-polygon is encoded as a headerless EWKB polygon:
/// `[endian_byte(1), poly_type_no_srid(4), ring_count(4), rings...]`
/// The SRID is carried only by the outer envelope.
pub(crate) fn encode_multipolygon_into<B: BufMut + ?Sized>(mp: &super::MultiPolygon, buf: &mut B) {
    push_outer_header(buf, TYPE_MULTIPOLYGON);
    let poly_n = encode_count_u32(mp.polygons.len(), "MultiPolygon::encode: polygon count");
    buf.put_slice(&poly_n.to_le_bytes());
    for poly in &mp.polygons {
        buf.put_u8(ENDIAN_BYTE);
        buf.put_slice(&SUBTYPE_POLYGON);
        let ring_n = encode_count_u32(poly.rings.len(), "MultiPolygon::encode: ring count");
        buf.put_slice(&ring_n.to_le_bytes());
        for ring in &poly.rings {
            let pt_n = encode_count_u32(ring.len(), "MultiPolygon::encode: point count");
            buf.put_slice(&pt_n.to_le_bytes());
            for p in ring {
                push_coord_pair(buf, p.lon, p.lat);
            }
        }
    }
}

/// Compute the exact EWKB byte length for a `MultiPolygon`. Each sub-polygon
/// header is 5 bytes (endian + type word, no SRID).
pub(crate) fn multipolygon_byte_len(mp: &super::MultiPolygon) -> usize {
    let mut len = 9 + 4;
    for poly in &mp.polygons {
        len += 5 + 4 + poly.rings.len() * 4;
        for ring in &poly.rings {
            len += ring.len() * 16;
        }
    }
    len
}

/// Decode an EWKB buffer into a `MultiPolygon`.
pub(crate) fn decode_multipolygon(bytes: &[u8]) -> Result<super::MultiPolygon, GeoError> {
    let pos = read_outer_header(bytes, TYPE_MULTIPOLYGON)?;
    let (poly_count, mut pos) =
        read_count(bytes, pos, POLYGON_MEMBER_MIN_BYTES, "MultiPolygon polygon")?;
    let mut polygons = reserve_exact(poly_count, "MultiPolygon polygon")?;
    for pi in 0..poly_count {
        // Sub-polygon header: endian(1) + type_word(4) = 5 bytes.
        if pos + 5 > bytes.len() {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiPolygon sub-polygon {pi} header truncated at offset {pos}"
            )));
        }
        if bytes[pos] != ENDIAN_BYTE {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiPolygon sub-polygon {pi}: expected little-endian marker, got 0x{:02X}",
                bytes[pos]
            )));
        }
        if bytes[pos + 1..pos + 5] != SUBTYPE_POLYGON {
            return Err(GeoError::MalformedEwkb(format!(
                "MultiPolygon sub-polygon {pi}: unexpected type word {:?}",
                &bytes[pos + 1..pos + 5]
            )));
        }
        pos += 5;
        let label = format!("MultiPolygon sub-polygon {pi}");
        let (poly, next_pos) = decode_polygon_body(bytes, pos, &label)?;
        polygons.push(poly);
        pos = next_pos;
    }
    super::MultiPolygon::new(polygons).map_err(|e| {
        GeoError::MalformedEwkb(format!("decoded MultiPolygon failed validation: {e}"))
    })
}

// ── tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod postgis_fixtures;

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    use super::*;
    use crate::geo::{GeoPoint, LineString, MultiLineString, MultiPoint, MultiPolygon, Polygon};

    // Overflow guard fires when count exceeds u32::MAX.
    // We use (u32::MAX as usize) + 1 to produce the smallest overflow value.
    // expected = substring of the full panic message:
    //   "{kind} {n} overflows u32 wire limit"

    #[test]
    #[should_panic(expected = "LineString::encode: point count")]
    fn linestring_point_count_overflow_panics() {
        encode_count_u32((u32::MAX as usize) + 1, "LineString::encode: point count");
    }

    #[test]
    #[should_panic(expected = "Polygon::encode: ring count")]
    fn polygon_ring_count_overflow_panics() {
        encode_count_u32((u32::MAX as usize) + 1, "Polygon::encode: ring count");
    }

    #[test]
    #[should_panic(expected = "Polygon::encode: point count")]
    fn polygon_point_count_overflow_panics() {
        encode_count_u32((u32::MAX as usize) + 1, "Polygon::encode: point count");
    }

    #[test]
    #[should_panic(expected = "MultiPoint::encode: point count")]
    fn multipoint_point_count_overflow_panics() {
        encode_count_u32((u32::MAX as usize) + 1, "MultiPoint::encode: point count");
    }

    #[test]
    #[should_panic(expected = "MultiLineString::encode: line count")]
    fn multilinestring_line_count_overflow_panics() {
        encode_count_u32(
            (u32::MAX as usize) + 1,
            "MultiLineString::encode: line count",
        );
    }

    #[test]
    #[should_panic(expected = "MultiLineString::encode: point count")]
    fn multilinestring_point_count_overflow_panics() {
        encode_count_u32(
            (u32::MAX as usize) + 1,
            "MultiLineString::encode: point count",
        );
    }

    #[test]
    #[should_panic(expected = "MultiPolygon::encode: polygon count")]
    fn multipolygon_polygon_count_overflow_panics() {
        encode_count_u32(
            (u32::MAX as usize) + 1,
            "MultiPolygon::encode: polygon count",
        );
    }

    #[test]
    #[should_panic(expected = "MultiPolygon::encode: ring count")]
    fn multipolygon_ring_count_overflow_panics() {
        encode_count_u32((u32::MAX as usize) + 1, "MultiPolygon::encode: ring count");
    }

    #[test]
    #[should_panic(expected = "MultiPolygon::encode: point count")]
    fn multipolygon_point_count_overflow_panics() {
        encode_count_u32((u32::MAX as usize) + 1, "MultiPolygon::encode: point count");
    }

    // Normal sizes (0 ..= u32::MAX) should produce the correct u32 value.
    #[test]
    fn small_counts_do_not_panic() {
        assert_eq!(encode_count_u32(0, "any"), 0u32);
        assert_eq!(encode_count_u32(1, "any"), 1u32);
        assert_eq!(encode_count_u32(u32::MAX as usize, "any"), u32::MAX);
    }

    // ── decode: counts declared by untrusted input ───────────────────────────

    /// A count no empty body can back: two elements' worth of bytes with none present.
    const UNBACKED_COUNT: u32 = 2;

    /// The 9-byte outer header (endian byte, type word, SRID) and nothing else.
    fn outer(type_word: [u8; 4]) -> Vec<u8> {
        let mut v = vec![ENDIAN_BYTE];
        v.extend_from_slice(&type_word);
        v.extend_from_slice(&SRID_BYTES);
        v
    }

    fn push_count(buf: &mut Vec<u8>, n: u32) {
        buf.extend_from_slice(&n.to_le_bytes());
    }

    /// The 5-byte header of a headerless `Multi*` member: endian byte and type word.
    fn push_member_header(buf: &mut Vec<u8>, subtype: [u8; 4]) {
        buf.push(ENDIAN_BYTE);
        buf.extend_from_slice(&subtype);
    }

    /// A count rejection carries "remain after offset", which no geometry-validation
    /// message contains (several of those say "needs at least").
    fn assert_count_rejected<T: std::fmt::Debug>(result: Result<T, GeoError>, context: &str) {
        match result {
            Err(GeoError::MalformedEwkb(msg)) => assert!(
                msg.contains("remain after offset"),
                "{context}: expected a count-vs-remaining-bytes rejection, got {msg:?}"
            ),
            other => panic!("{context}: expected MalformedEwkb, got {other:?}"),
        }
    }

    // One builder per counted site: the outer header, the enclosing counts and
    // member headers needed to reach the site, the count `n`, and no element bytes.

    fn linestring_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_LINESTRING);
        push_count(&mut v, n);
        v
    }

    fn polygon_rings_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_POLYGON);
        push_count(&mut v, n);
        v
    }

    fn polygon_points_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_POLYGON);
        push_count(&mut v, 1);
        push_count(&mut v, n);
        v
    }

    fn multipoint_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_MULTIPOINT);
        push_count(&mut v, n);
        v
    }

    fn multilinestring_lines_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_MULTILINESTRING);
        push_count(&mut v, n);
        v
    }

    fn multilinestring_points_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_MULTILINESTRING);
        push_count(&mut v, 1);
        push_member_header(&mut v, SUBTYPE_LINESTRING);
        push_count(&mut v, n);
        v
    }

    fn multipolygon_polygons_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_MULTIPOLYGON);
        push_count(&mut v, n);
        v
    }

    fn multipolygon_rings_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_MULTIPOLYGON);
        push_count(&mut v, 1);
        push_member_header(&mut v, SUBTYPE_POLYGON);
        push_count(&mut v, n);
        v
    }

    fn multipolygon_points_buf(n: u32) -> Vec<u8> {
        let mut v = outer(TYPE_MULTIPOLYGON);
        push_count(&mut v, 1);
        push_member_header(&mut v, SUBTYPE_POLYGON);
        push_count(&mut v, 1);
        push_count(&mut v, n);
        v
    }

    /// The decoder a buffer is meant for, so one table can drive every site.
    #[derive(Clone, Copy, Debug)]
    enum Kind {
        LineString,
        Polygon,
        MultiPoint,
        MultiLineString,
        MultiPolygon,
    }

    fn decode_any(kind: Kind, bytes: &[u8]) -> Result<(), GeoError> {
        match kind {
            Kind::LineString => decode_linestring(bytes).map(drop),
            Kind::Polygon => decode_polygon(bytes).map(drop),
            Kind::MultiPoint => decode_multipoint(bytes).map(drop),
            Kind::MultiLineString => decode_multilinestring(bytes).map(drop),
            Kind::MultiPolygon => decode_multipolygon(bytes).map(drop),
        }
    }

    type BufferBuilder = fn(u32) -> Vec<u8>;

    /// Every counted site: label, decoder kind, and the builder for a buffer whose
    /// count at that site is the builder's argument.
    const SITES: [(&str, Kind, BufferBuilder); 9] = [
        ("LineString points", Kind::LineString, linestring_buf),
        ("Polygon rings", Kind::Polygon, polygon_rings_buf),
        ("Polygon ring points", Kind::Polygon, polygon_points_buf),
        ("MultiPoint points", Kind::MultiPoint, multipoint_buf),
        (
            "MultiLineString lines",
            Kind::MultiLineString,
            multilinestring_lines_buf,
        ),
        (
            "MultiLineString points",
            Kind::MultiLineString,
            multilinestring_points_buf,
        ),
        (
            "MultiPolygon polygons",
            Kind::MultiPolygon,
            multipolygon_polygons_buf,
        ),
        (
            "MultiPolygon rings",
            Kind::MultiPolygon,
            multipolygon_rings_buf,
        ),
        (
            "MultiPolygon ring points",
            Kind::MultiPolygon,
            multipolygon_points_buf,
        ),
    ];

    #[test]
    fn linestring_decode_rejects_count_exceeding_remaining_bytes() {
        assert_count_rejected(
            decode_linestring(&linestring_buf(UNBACKED_COUNT)),
            "LineString count",
        );
    }

    #[test]
    fn polygon_decode_rejects_ring_count_exceeding_remaining_bytes() {
        assert_count_rejected(
            decode_polygon(&polygon_rings_buf(UNBACKED_COUNT)),
            "Polygon ring count",
        );
    }

    #[test]
    fn polygon_decode_rejects_ring_point_count_exceeding_remaining_bytes() {
        assert_count_rejected(
            decode_polygon(&polygon_points_buf(UNBACKED_COUNT)),
            "Polygon ring point count",
        );
    }

    #[test]
    fn multipoint_decode_rejects_count_exceeding_remaining_bytes() {
        assert_count_rejected(
            decode_multipoint(&multipoint_buf(UNBACKED_COUNT)),
            "MultiPoint count",
        );
    }

    #[test]
    fn multilinestring_decode_rejects_line_count_exceeding_remaining_bytes() {
        assert_count_rejected(
            decode_multilinestring(&multilinestring_lines_buf(UNBACKED_COUNT)),
            "MultiLineString line count",
        );
    }

    #[test]
    fn multilinestring_decode_rejects_point_count_exceeding_remaining_bytes() {
        assert_count_rejected(
            decode_multilinestring(&multilinestring_points_buf(UNBACKED_COUNT)),
            "MultiLineString point count",
        );
    }

    #[test]
    fn multipolygon_decode_rejects_polygon_count_exceeding_remaining_bytes() {
        assert_count_rejected(
            decode_multipolygon(&multipolygon_polygons_buf(UNBACKED_COUNT)),
            "MultiPolygon polygon count",
        );
    }

    #[test]
    fn multipolygon_decode_rejects_nested_ring_and_point_counts() {
        assert_count_rejected(
            decode_multipolygon(&multipolygon_rings_buf(UNBACKED_COUNT)),
            "MultiPolygon ring count",
        );
        assert_count_rejected(
            decode_multipolygon(&multipolygon_points_buf(UNBACKED_COUNT)),
            "MultiPolygon ring point count",
        );
    }

    // ── read_count / reserve_exact ───────────────────────────────────────────

    /// The message of a `MalformedEwkb` error; fails the test on any other outcome.
    fn malformed_message<T: std::fmt::Debug>(result: Result<T, GeoError>) -> String {
        match result {
            Err(GeoError::MalformedEwkb(msg)) => msg,
            other => panic!("expected MalformedEwkb, got {other:?}"),
        }
    }

    #[test]
    fn read_count_accepts_exact_fit_and_rejects_one_byte_short() {
        let mut buf = Vec::new();
        push_count(&mut buf, 2);
        buf.extend_from_slice(&[0u8; 32]);
        assert_eq!(read_count(&buf, 0, COORD_PAIR_BYTES, "x").unwrap(), (2, 4));

        buf.pop();
        assert_count_rejected(read_count(&buf, 0, COORD_PAIR_BYTES, "x"), "one byte short");
    }

    #[test]
    fn read_count_measures_remaining_bytes_from_the_count_offset() {
        // Three unrelated leading bytes, then a count of 1 and exactly one coordinate pair.
        let mut buf = vec![0xAA; 3];
        push_count(&mut buf, 1);
        buf.extend_from_slice(&[0u8; 16]);
        assert_eq!(read_count(&buf, 3, COORD_PAIR_BYTES, "x").unwrap(), (1, 7));

        buf.pop();
        let msg = malformed_message(read_count(&buf, 3, COORD_PAIR_BYTES, "x"));
        assert!(
            msg.contains("only 15 remain after offset 7"),
            "unexpected message: {msg:?}"
        );
    }

    #[test]
    fn read_count_does_not_overflow_at_u32_max() {
        let mut buf = Vec::new();
        push_count(&mut buf, u32::MAX);
        // `u32::MAX` times the widest per-element size is the largest product the
        // helper ever forms; it must be rejected, not wrapped.
        assert_count_rejected(
            read_count(&buf, 0, MULTIPOINT_MEMBER_BYTES, "x"),
            "u32::MAX count",
        );
    }

    #[test]
    fn read_count_accepts_zero_count_with_no_trailing_bytes() {
        let mut buf = Vec::new();
        push_count(&mut buf, 0);
        assert_eq!(read_count(&buf, 0, COORD_PAIR_BYTES, "x").unwrap(), (0, 4));
    }

    #[test]
    fn read_count_rejects_a_truncated_count_header() {
        let msg = malformed_message(read_count(&[1, 0, 0], 0, COORD_PAIR_BYTES, "x"));
        assert!(
            msg.contains("buffer too short to read u32"),
            "unexpected message: {msg:?}"
        );
    }

    #[test]
    fn reserve_exact_reports_unrepresentable_capacity_as_an_error() {
        // `usize::MAX / 8` eight-byte elements exceed `isize::MAX` bytes on every
        // target, so the layout check fails before any allocation is attempted.
        let msg = malformed_message(reserve_exact::<u64>(usize::MAX / 8, "x"));
        assert!(
            msg.contains("cannot be reserved"),
            "unexpected message: {msg:?}"
        );

        let v = reserve_exact::<u8>(4, "x").unwrap();
        assert!(v.capacity() >= 4);
    }

    // ── minimum member sizes ─────────────────────────────────────────────────

    #[test]
    fn minimal_members_pass_the_count_bound_and_fail_later_validation() {
        // Each buffer holds the smallest element its counted site allows, so it meets
        // the per-element minimum exactly. It must get past the count check and be
        // rejected for what it contains, which proves the minima are not over-strict.
        let cases = [
            (
                "MultiLineString with one empty sub-linestring",
                Kind::MultiLineString,
                multilinestring_points_buf(0),
                22,
                "got 0 point(s)",
            ),
            (
                "MultiPolygon with one ringless sub-polygon",
                Kind::MultiPolygon,
                multipolygon_rings_buf(0),
                22,
                "Polygon needs at least one ring",
            ),
            (
                "Polygon with one empty ring",
                Kind::Polygon,
                polygon_points_buf(0),
                17,
                "outer ring needs at least 4 points",
            ),
        ];
        for (label, kind, bytes, expected_len, semantic) in cases {
            assert_eq!(bytes.len(), expected_len, "{label}: fixture length");
            let msg = malformed_message(decode_any(kind, &bytes));
            assert!(
                msg.contains("failed validation:"),
                "{label}: expected a validation failure, got {msg:?}"
            );
            assert!(
                !msg.contains("remain after offset"),
                "{label}: rejected by the count bound: {msg:?}"
            );
            assert!(
                msg.contains(semantic),
                "{label}: expected {semantic:?}, got {msg:?}"
            );
        }
    }

    fn pt(lat: f64, lon: f64) -> GeoPoint {
        GeoPoint::new(lat, lon).unwrap()
    }

    /// A closed four-point ring whose vertices are offset by `shift` degrees.
    fn ring(shift: f64) -> Vec<GeoPoint> {
        vec![
            pt(shift, shift),
            pt(shift, shift + 1.0),
            pt(shift + 1.0, shift + 1.0),
            pt(shift, shift),
        ]
    }

    /// A three-point line whose latitudes are offset by `shift` degrees.
    fn line(shift: f64) -> LineString {
        LineString::new(&[pt(shift, 0.0), pt(shift, 1.0), pt(shift + 1.0, 1.0)]).unwrap()
    }

    /// The difference between two encoder byte lengths, as the `u64` the wire constants use.
    fn grew_by(bigger: usize, smaller: usize) -> u64 {
        u64::try_from(bigger - smaller).unwrap()
    }

    #[test]
    fn wire_size_constants_match_the_encoders() {
        // One more point in a `LineString`.
        let ls_two = LineString::new(&[pt(0.0, 0.0), pt(1.0, 1.0)]).unwrap();
        let ls_three = LineString::new(&[pt(0.0, 0.0), pt(1.0, 1.0), pt(2.0, 2.0)]).unwrap();
        assert_eq!(
            grew_by(linestring_byte_len(&ls_three), linestring_byte_len(&ls_two)),
            COORD_PAIR_BYTES
        );

        // One more `MultiPoint` member.
        let mp_one = MultiPoint::new(&[pt(0.0, 0.0)]).unwrap();
        let mp_two = MultiPoint::new(&[pt(0.0, 0.0), pt(1.0, 1.0)]).unwrap();
        assert_eq!(
            grew_by(multipoint_byte_len(&mp_two), multipoint_byte_len(&mp_one)),
            MULTIPOINT_MEMBER_BYTES
        );

        // One more `Polygon` ring: its point count plus four coordinate pairs.
        let solid = Polygon::with_ring(ring(0.0)).unwrap();
        let holed = Polygon::with_holes(ring(0.0), vec![ring(2.0)]).unwrap();
        assert_eq!(
            grew_by(polygon_byte_len(&holed), polygon_byte_len(&solid)),
            RING_MIN_BYTES + 4 * COORD_PAIR_BYTES
        );

        // One more `MultiLineString` member: its header plus two coordinate pairs.
        let one_line = MultiLineString::new(vec![ls_two.clone()]).unwrap();
        let two_lines = MultiLineString::new(vec![ls_two.clone(), ls_two]).unwrap();
        assert_eq!(
            grew_by(
                multilinestring_byte_len(&two_lines),
                multilinestring_byte_len(&one_line)
            ),
            LINESTRING_MEMBER_MIN_BYTES + 2 * COORD_PAIR_BYTES
        );

        // One more `MultiPolygon` member: its header, one ring count and one four-point ring.
        let one_polygon = MultiPolygon::new(vec![solid.clone()]).unwrap();
        let two_polygons = MultiPolygon::new(vec![solid.clone(), solid]).unwrap();
        assert_eq!(
            grew_by(
                multipolygon_byte_len(&two_polygons),
                multipolygon_byte_len(&one_polygon)
            ),
            POLYGON_MEMBER_MIN_BYTES + RING_MIN_BYTES + 4 * COORD_PAIR_BYTES
        );
    }

    // ── hostile counts and mutation sweeps ───────────────────────────────────

    /// Counts a hostile buffer might declare, from the largest `u32` down to a size
    /// that is still far beyond anything the sample encodings below can back.
    const HOSTILE_COUNTS: [u32; 8] = [
        u32::MAX,
        u32::MAX - 1,
        0x8000_0000,
        0x7FFF_FFFF,
        0x1000_0000,
        0x0100_0000,
        1_000_000,
        100_000,
    ];

    #[test]
    fn hostile_counts_are_rejected_at_every_site() {
        for (label, kind, build) in SITES {
            for n in HOSTILE_COUNTS {
                assert_count_rejected(
                    decode_any(kind, &build(n)),
                    &format!("{label} count {n:#x}"),
                );
            }
        }
    }

    /// One valid encoding per decodable kind, built through the public constructors,
    /// followed by the same kinds as captured from PostGIS.
    fn samples() -> Vec<(Kind, Vec<u8>)> {
        let polygon = Polygon::with_holes(ring(0.0), vec![ring(2.0)]).unwrap();
        vec![
            (Kind::LineString, line(0.0).to_ewkb_bytes()),
            (Kind::Polygon, polygon.to_ewkb_bytes()),
            (
                Kind::MultiPoint,
                MultiPoint::new(&[pt(0.0, 0.0), pt(1.0, 1.0)])
                    .unwrap()
                    .to_ewkb_bytes(),
            ),
            (
                Kind::MultiLineString,
                MultiLineString::new(vec![line(0.0), line(2.0)])
                    .unwrap()
                    .to_ewkb_bytes(),
            ),
            (
                Kind::MultiPolygon,
                MultiPolygon::new(vec![Polygon::with_ring(ring(5.0)).unwrap(), polygon])
                    .unwrap()
                    .to_ewkb_bytes(),
            ),
            (Kind::LineString, hex(postgis_fixtures::LINESTRING)),
            (Kind::Polygon, hex(postgis_fixtures::POLYGON)),
            (Kind::MultiPoint, hex(postgis_fixtures::MULTIPOINT)),
            (
                Kind::MultiLineString,
                hex(postgis_fixtures::MULTILINESTRING),
            ),
            (Kind::MultiPolygon, hex(postgis_fixtures::MULTIPOLYGON)),
        ]
    }

    #[test]
    fn every_strict_prefix_of_a_valid_encoding_is_rejected() {
        for (kind, bytes) in samples() {
            decode_any(kind, &bytes)
                .unwrap_or_else(|e| panic!("{kind:?}: the full encoding must decode: {e}"));
            for len in 0..bytes.len() {
                assert!(
                    decode_any(kind, &bytes[..len]).is_err(),
                    "{kind:?}: a {len}-byte prefix of a {}-byte encoding must be rejected",
                    bytes.len()
                );
            }
        }
    }

    #[test]
    fn overwriting_any_four_byte_window_with_a_hostile_count_never_panics() {
        for (kind, bytes) in samples() {
            // Every byte offset past the outer header, not only count-aligned ones, so
            // counts land on coordinates and member headers as well as on real counts.
            for pos in 9..bytes.len().saturating_sub(3) {
                for n in HOSTILE_COUNTS {
                    let mut mutated = bytes.clone();
                    mutated[pos..pos + 4].copy_from_slice(&n.to_le_bytes());
                    // Depending on what was overwritten the decode may succeed or fail;
                    // the pass condition is that it returns at all (no panic, no abort)
                    // and that every rejection is reported as malformed EWKB.
                    if let Err(e) = decode_any(kind, &mutated) {
                        assert!(
                            matches!(e, GeoError::MalformedEwkb(_)),
                            "{kind:?}: window at {pos} set to {n:#x} gave {e:?}"
                        );
                    }
                }
            }
        }
    }

    // ── allocation reuse ─────────────────────────────────────────────────────
    //
    // A decoder reserves storage for the elements it is about to read, and the
    // geometry it returns must keep that same storage: copying the elements into a
    // second vector would allocate the same amount again, outside the fallible
    // reservation. These tests count allocations of one exact size on the calling
    // thread, so small inputs are enough and tests running on other threads cannot
    // disturb the count.

    thread_local! {
        /// The allocation size being counted on this thread, if any.
        static WATCHED_SIZE: Cell<Option<usize>> = const { Cell::new(None) };
        /// Allocations of the watched size made on this thread since the watch began.
        static WATCHED_HITS: Cell<usize> = const { Cell::new(0) };
    }

    fn note_allocation(size: usize) {
        if WATCHED_SIZE.get() == Some(size) {
            WATCHED_HITS.set(WATCHED_HITS.get() + 1);
        }
    }

    /// The system allocator, plus a per-thread count of allocations of one size.
    struct WatchingAllocator;

    // SAFETY: every method forwards its arguments unchanged to `System`, which
    // upholds the `GlobalAlloc` contract. The counters are `const`-initialised
    // thread-locals without destructors, so touching them never allocates and
    // cannot recurse into the allocator.
    unsafe impl GlobalAlloc for WatchingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            note_allocation(layout.size());
            // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            note_allocation(layout.size());
            // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc_zeroed`.
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            note_allocation(new_size);
            // SAFETY: the caller upholds the contract of `GlobalAlloc::realloc`; `ptr`
            // was allocated by `System` through this allocator with `layout`.
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: the caller upholds the contract of `GlobalAlloc::dealloc`; `ptr`
            // was allocated by `System` through this allocator with `layout`.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: WatchingAllocator = WatchingAllocator;

    /// Run `f`, returning its result and how many allocations of exactly `size` bytes
    /// it made on the calling thread.
    fn count_allocations_of<R>(size: usize, f: impl FnOnce() -> R) -> (R, usize) {
        WATCHED_HITS.set(0);
        WATCHED_SIZE.set(Some(size));
        let result = f();
        WATCHED_SIZE.set(None);
        (result, WATCHED_HITS.get())
    }

    const POINT_BYTES: usize = std::mem::size_of::<GeoPoint>();

    /// `count` distinct in-range points, shifted north by `shift` degrees.
    fn spread(count: u32, shift: f64) -> Vec<GeoPoint> {
        (0..count)
            .map(|i| pt(shift + f64::from(i) * 0.5, f64::from(i)))
            .collect()
    }

    /// A closed ring of `len` points: the last point repeats the first.
    fn closed_ring(len: u32, shift: f64) -> Vec<GeoPoint> {
        let mut ring = spread(len - 1, shift);
        ring.push(ring[0]);
        ring
    }

    #[test]
    fn linestring_decode_keeps_the_storage_it_reserved() {
        let points = spread(37, 0.0);
        let bytes = LineString::new(&points).unwrap().to_ewkb_bytes();
        let (decoded, allocations) =
            count_allocations_of(points.len() * POINT_BYTES, || decode_linestring(&bytes));
        assert_eq!(decoded.unwrap().points(), points.as_slice());
        assert_eq!(
            allocations, 1,
            "decoding must not copy the points it reserved"
        );
    }

    #[test]
    fn multipoint_decode_keeps_the_storage_it_reserved() {
        let points = spread(41, 0.0);
        let bytes = MultiPoint::new(&points).unwrap().to_ewkb_bytes();
        let (decoded, allocations) =
            count_allocations_of(points.len() * POINT_BYTES, || decode_multipoint(&bytes));
        assert_eq!(decoded.unwrap().points(), points.as_slice());
        assert_eq!(
            allocations, 1,
            "decoding must not copy the points it reserved"
        );
    }

    #[test]
    fn multilinestring_decode_keeps_the_storage_each_line_reserved() {
        let lines: Vec<LineString> = (0..3)
            .map(|k| LineString::new(&spread(29, f64::from(k) * 10.0)).unwrap())
            .collect();
        let bytes = MultiLineString::new(lines.clone()).unwrap().to_ewkb_bytes();
        let (decoded, allocations) =
            count_allocations_of(29 * POINT_BYTES, || decode_multilinestring(&bytes));
        assert_eq!(decoded.unwrap().lines(), lines.as_slice());
        assert_eq!(
            allocations, 3,
            "each line must keep the storage reserved for its points"
        );
    }

    #[test]
    fn polygon_decode_keeps_the_storage_each_ring_reserved() {
        let (outer, hole) = (closed_ring(23, 0.0), closed_ring(23, 40.0));
        let bytes = Polygon::with_holes(outer.clone(), vec![hole.clone()])
            .unwrap()
            .to_ewkb_bytes();
        let (decoded, allocations) =
            count_allocations_of(23 * POINT_BYTES, || decode_polygon(&bytes));
        assert_eq!(decoded.unwrap().rings(), [outer, hole].as_slice());
        assert_eq!(
            allocations, 2,
            "each ring must keep the storage reserved for its points"
        );
    }

    #[test]
    fn multipolygon_decode_keeps_the_storage_each_ring_reserved() {
        let polygon = |shift: f64| {
            Polygon::with_holes(closed_ring(23, shift), vec![closed_ring(23, shift + 20.0)])
                .unwrap()
        };
        let polygons = vec![polygon(0.0), polygon(40.0)];
        let bytes = MultiPolygon::new(polygons.clone()).unwrap().to_ewkb_bytes();
        let (decoded, allocations) =
            count_allocations_of(23 * POINT_BYTES, || decode_multipolygon(&bytes));
        assert_eq!(decoded.unwrap().polygons(), polygons.as_slice());
        assert_eq!(
            allocations, 4,
            "each ring must keep the storage reserved for its points"
        );
    }

    // ── bytes captured from PostGIS ──────────────────────────────────────────
    //
    // The constants in `postgis_fixtures` are what a real server sends for
    // `geography` values. They pin the layout the decoders must accept without
    // relying on this module's own encoders, and the subset they must refuse.

    /// Decode a hex string into bytes; the PostGIS fixtures are written as hex.
    fn hex(digits: &str) -> Vec<u8> {
        assert!(digits.len().is_multiple_of(2), "odd number of hex digits");
        (0..digits.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).expect("a pair of hex digits"))
            .collect()
    }

    /// Points from `(longitude, latitude)` pairs, the order EWKT and EWKB use.
    fn lon_lat(pairs: &[(f64, f64)]) -> Vec<GeoPoint> {
        pairs.iter().map(|&(lon, lat)| pt(lat, lon)).collect()
    }

    #[test]
    fn postgis_point_decodes_to_the_expected_coordinates() {
        let bytes = hex(postgis_fixtures::POINT);
        assert_eq!(decode_point(&bytes).unwrap(), (-122.4194, 37.7749));

        let point = pt(37.7749, -122.4194);
        assert_eq!(GeoPoint::from_ewkb_bytes(&bytes).unwrap(), point);
        assert_eq!(
            point.to_ewkb_bytes(),
            bytes,
            "the encoder must produce the bytes PostGIS sends"
        );
    }

    #[test]
    fn postgis_linestring_decodes_to_the_expected_coordinates() {
        let bytes = hex(postgis_fixtures::LINESTRING);
        let decoded = decode_linestring(&bytes).unwrap();
        let expected = lon_lat(&[(-122.4194, 37.7749), (-74.006, 40.7128), (2.3522, 48.8566)]);
        assert_eq!(decoded.points(), expected.as_slice());
        assert_eq!(
            decoded.to_ewkb_bytes(),
            bytes,
            "the encoder must produce the bytes PostGIS sends"
        );
    }

    #[test]
    fn postgis_polygon_decodes_to_the_expected_coordinates() {
        let bytes = hex(postgis_fixtures::POLYGON);
        let decoded = decode_polygon(&bytes).unwrap();
        let outer = lon_lat(&[
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 10.0),
            (0.0, 10.0),
            (0.0, 0.0),
        ]);
        let hole = lon_lat(&[(2.0, 2.0), (2.0, 4.0), (4.0, 4.0), (4.0, 2.0), (2.0, 2.0)]);
        assert_eq!(decoded.rings(), [outer, hole].as_slice());
        assert_eq!(
            decoded.to_ewkb_bytes(),
            bytes,
            "the encoder must produce the bytes PostGIS sends"
        );
    }

    #[test]
    fn postgis_multipoint_decodes_to_the_expected_coordinates() {
        let bytes = hex(postgis_fixtures::MULTIPOINT);
        let decoded = decode_multipoint(&bytes).unwrap();
        let expected = lon_lat(&[(-122.4194, 37.7749), (-74.006, 40.7128)]);
        assert_eq!(decoded.points(), expected.as_slice());
        assert_eq!(
            decoded.to_ewkb_bytes(),
            bytes,
            "the encoder must produce the bytes PostGIS sends"
        );
    }

    #[test]
    fn postgis_multilinestring_decodes_to_the_expected_coordinates() {
        let bytes = hex(postgis_fixtures::MULTILINESTRING);
        let decoded = decode_multilinestring(&bytes).unwrap();
        let expected = [
            LineString::new(&lon_lat(&[(0.0, 0.0), (1.0, 1.0), (2.0, 0.0)])).unwrap(),
            LineString::new(&lon_lat(&[(10.0, 10.0), (11.0, 11.0)])).unwrap(),
        ];
        assert_eq!(decoded.lines(), expected.as_slice());
        assert_eq!(
            decoded.to_ewkb_bytes(),
            bytes,
            "the encoder must produce the bytes PostGIS sends"
        );
    }

    #[test]
    fn postgis_multipolygon_decodes_to_the_expected_coordinates() {
        let bytes = hex(postgis_fixtures::MULTIPOLYGON);
        let decoded = decode_multipolygon(&bytes).unwrap();
        let square = lon_lat(&[(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (0.0, 4.0), (0.0, 0.0)]);
        let outer = lon_lat(&[
            (10.0, 10.0),
            (14.0, 10.0),
            (14.0, 14.0),
            (10.0, 14.0),
            (10.0, 10.0),
        ]);
        let hole = lon_lat(&[
            (11.0, 11.0),
            (11.0, 12.0),
            (12.0, 12.0),
            (12.0, 11.0),
            (11.0, 11.0),
        ]);
        let expected = [
            Polygon::with_ring(square).unwrap(),
            Polygon::with_holes(outer, vec![hole]).unwrap(),
        ];
        assert_eq!(decoded.polygons(), expected.as_slice());
        assert_eq!(
            decoded.to_ewkb_bytes(),
            bytes,
            "the encoder must produce the bytes PostGIS sends"
        );
    }

    #[test]
    fn postgis_empty_geographies_are_rejected_by_the_non_empty_rules() {
        // An empty collection declares a count of zero, which passes the count bound
        // and is then refused by the same rule the type's constructor enforces.
        let cases = [
            (
                Kind::LineString,
                postgis_fixtures::LINESTRING_EMPTY,
                "got 0 point(s), need at least 2",
            ),
            (
                Kind::Polygon,
                postgis_fixtures::POLYGON_EMPTY,
                "Polygon needs at least one ring",
            ),
            (
                Kind::MultiPoint,
                postgis_fixtures::MULTIPOINT_EMPTY,
                "need at least 1 point",
            ),
            (
                Kind::MultiLineString,
                postgis_fixtures::MULTILINESTRING_EMPTY,
                "need at least 1 linestring",
            ),
            (
                Kind::MultiPolygon,
                postgis_fixtures::MULTIPOLYGON_EMPTY,
                "need at least 1 polygon",
            ),
        ];
        for (kind, digits, rule) in cases {
            let msg = malformed_message(decode_any(kind, &hex(digits)));
            assert!(
                msg.contains("failed validation:"),
                "{kind:?}: expected a validation failure, got {msg:?}"
            );
            assert!(
                msg.contains(rule),
                "{kind:?}: expected {rule:?}, got {msg:?}"
            );
        }
    }

    #[test]
    fn postgis_z_and_m_geographies_are_rejected_as_a_different_geometry_type() {
        // Z and M flags change the type word, so these never reach the element reads.
        let cases = [
            (
                "LineString Z",
                Kind::LineString,
                postgis_fixtures::LINESTRING_Z,
            ),
            (
                "LineString M",
                Kind::LineString,
                postgis_fixtures::LINESTRING_M,
            ),
            (
                "LineString ZM",
                Kind::LineString,
                postgis_fixtures::LINESTRING_ZM,
            ),
            ("Polygon Z", Kind::Polygon, postgis_fixtures::POLYGON_Z),
            ("Polygon ZM", Kind::Polygon, postgis_fixtures::POLYGON_ZM),
            (
                "MultiPoint Z",
                Kind::MultiPoint,
                postgis_fixtures::MULTIPOINT_Z,
            ),
            (
                "MultiPoint M",
                Kind::MultiPoint,
                postgis_fixtures::MULTIPOINT_M,
            ),
            (
                "MultiLineString Z",
                Kind::MultiLineString,
                postgis_fixtures::MULTILINESTRING_Z,
            ),
            (
                "MultiPolygon Z",
                Kind::MultiPolygon,
                postgis_fixtures::MULTIPOLYGON_Z,
            ),
        ];
        for (label, kind, digits) in cases {
            let msg = malformed_message(decode_any(kind, &hex(digits)));
            assert!(
                msg.contains("unexpected geometry type bytes"),
                "{label}: expected a type-word rejection, got {msg:?}"
            );
        }

        // A point with a Z ordinate is also longer than the fixed 25 bytes.
        let msg = malformed_message(decode_point(&hex(postgis_fixtures::POINT_Z)));
        assert!(
            msg.contains("expected 25 bytes, got 33"),
            "unexpected message: {msg:?}"
        );
    }
}
