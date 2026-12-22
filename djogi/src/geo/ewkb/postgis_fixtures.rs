//! Bytes PostGIS 3.6 sends for `geography` values in binary format, used as fixtures.
//!
//! Each constant holds the value produced by `COPY (SELECT '<EWKT>'::geography) TO
//! STDOUT (FORMAT binary)` for the EWKT in its doc comment. That runs the type's own
//! binary `send` function, the same one that produces the bytes a driver hands to
//! `FromSql`. Valid geometries are split along their wire structure, one element per
//! row, with a comment giving what the row decodes to. Z and M geometries only need
//! to show their type word, so their payload is left as plain rows.

/// `SRID=4326;POINT(-122.4194 37.7749)` (25 bytes)
pub(super) const POINT: &str = concat!(
    "0101000020e6100000",               // little-endian, Point, SRID flag, SRID 4326
    "50fc1873d79a5ec0d0d556ec2fe34240", // -122.4194 37.7749
);

/// `SRID=4326;LINESTRING(-122.4194 37.7749, -74.006 40.7128, 2.3522 48.8566)` (61 bytes)
pub(super) const LINESTRING: &str = concat!(
    "0102000020e6100000", // little-endian, LineString, SRID flag, SRID 4326
    "03000000",           // 3 points
    "50fc1873d79a5ec0d0d556ec2fe34240", // -122.4194 37.7749
    "aaf1d24d628052c05e4bc8073d5b4440", // -74.006 40.7128
    "a835cd3b4ed1024076e09c11a56d4840", // 2.3522 48.8566
);

/// `SRID=4326;POLYGON((0 0, 10 0, 10 10, 0 10, 0 0), (2 2, 2 4, 4 4, 4 2, 2 2))` (181 bytes)
pub(super) const POLYGON: &str = concat!(
    "0103000020e6100000", // little-endian, Polygon, SRID flag, SRID 4326
    "02000000",           // 2 rings
    "05000000",           // 5 points
    "00000000000000000000000000000000", // 0 0
    "00000000000024400000000000000000", // 10 0
    "00000000000024400000000000002440", // 10 10
    "00000000000000000000000000002440", // 0 10
    "00000000000000000000000000000000", // 0 0
    "05000000",           // 5 points
    "00000000000000400000000000000040", // 2 2
    "00000000000000400000000000001040", // 2 4
    "00000000000010400000000000001040", // 4 4
    "00000000000010400000000000000040", // 4 2
    "00000000000000400000000000000040", // 2 2
);

/// `SRID=4326;MULTIPOINT((-122.4194 37.7749), (-74.006 40.7128))` (55 bytes)
pub(super) const MULTIPOINT: &str = concat!(
    "0104000020e6100000", // little-endian, MultiPoint, SRID flag, SRID 4326
    "02000000",           // 2 points
    "0101000000",         // little-endian, Point
    "50fc1873d79a5ec0d0d556ec2fe34240", // -122.4194 37.7749
    "0101000000",         // little-endian, Point
    "aaf1d24d628052c05e4bc8073d5b4440", // -74.006 40.7128
);

/// `SRID=4326;MULTILINESTRING((0 0, 1 1, 2 0), (10 10, 11 11))` (111 bytes)
pub(super) const MULTILINESTRING: &str = concat!(
    "0105000020e6100000", // little-endian, MultiLineString, SRID flag, SRID 4326
    "02000000",           // 2 lines
    "0102000000",         // little-endian, LineString
    "03000000",           // 3 points
    "00000000000000000000000000000000", // 0 0
    "000000000000f03f000000000000f03f", // 1 1
    "00000000000000400000000000000000", // 2 0
    "0102000000",         // little-endian, LineString
    "02000000",           // 2 points
    "00000000000024400000000000002440", // 10 10
    "00000000000026400000000000002640", // 11 11
);

/// `SRID=4326;MULTIPOLYGON(((0 0, 4 0, 4 4, 0 4, 0 0)), ((10 10, 14 10, 14 14, 10 14, 10 10), (11 11, 11 12, 12 12, 12 11, 11 11)))` (283 bytes)
pub(super) const MULTIPOLYGON: &str = concat!(
    "0106000020e6100000", // little-endian, MultiPolygon, SRID flag, SRID 4326
    "02000000",           // 2 polygons
    "0103000000",         // little-endian, Polygon
    "01000000",           // 1 ring
    "05000000",           // 5 points
    "00000000000000000000000000000000", // 0 0
    "00000000000010400000000000000000", // 4 0
    "00000000000010400000000000001040", // 4 4
    "00000000000000000000000000001040", // 0 4
    "00000000000000000000000000000000", // 0 0
    "0103000000",         // little-endian, Polygon
    "02000000",           // 2 rings
    "05000000",           // 5 points
    "00000000000024400000000000002440", // 10 10
    "0000000000002c400000000000002440", // 14 10
    "0000000000002c400000000000002c40", // 14 14
    "00000000000024400000000000002c40", // 10 14
    "00000000000024400000000000002440", // 10 10
    "05000000",           // 5 points
    "00000000000026400000000000002640", // 11 11
    "00000000000026400000000000002840", // 11 12
    "00000000000028400000000000002840", // 12 12
    "00000000000028400000000000002640", // 12 11
    "00000000000026400000000000002640", // 11 11
);

/// `SRID=4326;LINESTRING EMPTY` (13 bytes)
pub(super) const LINESTRING_EMPTY: &str = concat!(
    "0102000020e6100000", // little-endian, LineString, SRID flag, SRID 4326
    "00000000",           // 0 points
);

/// `SRID=4326;POLYGON EMPTY` (13 bytes)
pub(super) const POLYGON_EMPTY: &str = concat!(
    "0103000020e6100000", // little-endian, Polygon, SRID flag, SRID 4326
    "00000000",           // 0 rings
);

/// `SRID=4326;MULTIPOINT EMPTY` (13 bytes)
pub(super) const MULTIPOINT_EMPTY: &str = concat!(
    "0104000020e6100000", // little-endian, MultiPoint, SRID flag, SRID 4326
    "00000000",           // 0 points
);

/// `SRID=4326;MULTILINESTRING EMPTY` (13 bytes)
pub(super) const MULTILINESTRING_EMPTY: &str = concat!(
    "0105000020e6100000", // little-endian, MultiLineString, SRID flag, SRID 4326
    "00000000",           // 0 lines
);

/// `SRID=4326;MULTIPOLYGON EMPTY` (13 bytes)
pub(super) const MULTIPOLYGON_EMPTY: &str = concat!(
    "0106000020e6100000", // little-endian, MultiPolygon, SRID flag, SRID 4326
    "00000000",           // 0 polygons
);

/// `SRID=4326;POINT Z (1 2 3)` (33 bytes)
pub(super) const POINT_Z: &str = concat!(
    "01010000a0e6100000", // little-endian, Point, flags Z+SRID, SRID 4326
    "000000000000f03f00000000000000400000000000000840",
);

/// `SRID=4326;LINESTRING Z (0 0 1, 1 1 2)` (61 bytes)
pub(super) const LINESTRING_Z: &str = concat!(
    "01020000a0e6100000", // little-endian, LineString, flags Z+SRID, SRID 4326
    "0200000000000000000000000000000000000000000000000000f03f00000000",
    "0000f03f000000000000f03f0000000000000040",
);

/// `SRID=4326;LINESTRING M (0 0 1, 1 1 2)` (61 bytes)
pub(super) const LINESTRING_M: &str = concat!(
    "0102000060e6100000", // little-endian, LineString, flags M+SRID, SRID 4326
    "0200000000000000000000000000000000000000000000000000f03f00000000",
    "0000f03f000000000000f03f0000000000000040",
);

/// `SRID=4326;LINESTRING ZM (0 0 1 2, 1 1 3 4)` (77 bytes)
pub(super) const LINESTRING_ZM: &str = concat!(
    "01020000e0e6100000", // little-endian, LineString, flags Z+M+SRID, SRID 4326
    "0200000000000000000000000000000000000000000000000000f03f00000000",
    "00000040000000000000f03f000000000000f03f000000000000084000000000",
    "00001040",
);

/// `SRID=4326;POLYGON Z ((0 0 0, 1 0 0, 1 1 0, 0 0 0))` (113 bytes)
pub(super) const POLYGON_Z: &str = concat!(
    "01030000a0e6100000", // little-endian, Polygon, flags Z+SRID, SRID 4326
    "0100000004000000000000000000000000000000000000000000000000000000",
    "000000000000f03f00000000000000000000000000000000000000000000f03f",
    "000000000000f03f000000000000000000000000000000000000000000000000",
    "0000000000000000",
);

/// `SRID=4326;POLYGON ZM ((0 0 0 1, 1 0 0 1, 1 1 0 1, 0 0 0 1))` (145 bytes)
pub(super) const POLYGON_ZM: &str = concat!(
    "01030000e0e6100000", // little-endian, Polygon, flags Z+M+SRID, SRID 4326
    "0100000004000000000000000000000000000000000000000000000000000000",
    "000000000000f03f000000000000f03f00000000000000000000000000000000",
    "000000000000f03f000000000000f03f000000000000f03f0000000000000000",
    "000000000000f03f000000000000000000000000000000000000000000000000",
    "000000000000f03f",
);

/// `SRID=4326;MULTIPOINT Z ((0 0 1), (1 1 2))` (71 bytes)
pub(super) const MULTIPOINT_Z: &str = concat!(
    "01040000a0e6100000", // little-endian, MultiPoint, flags Z+SRID, SRID 4326
    "02000000010100008000000000000000000000000000000000000000000000f0",
    "3f0101000080000000000000f03f000000000000f03f0000000000000040",
);

/// `SRID=4326;MULTIPOINT M ((0 0 1), (1 1 2))` (71 bytes)
pub(super) const MULTIPOINT_M: &str = concat!(
    "0104000060e6100000", // little-endian, MultiPoint, flags M+SRID, SRID 4326
    "02000000010100004000000000000000000000000000000000000000000000f0",
    "3f0101000040000000000000f03f000000000000f03f0000000000000040",
);

/// `SRID=4326;MULTILINESTRING Z ((0 0 1, 1 1 2))` (70 bytes)
pub(super) const MULTILINESTRING_Z: &str = concat!(
    "01050000a0e6100000", // little-endian, MultiLineString, flags Z+SRID, SRID 4326
    "0100000001020000800200000000000000000000000000000000000000000000",
    "000000f03f000000000000f03f000000000000f03f0000000000000040",
);

/// `SRID=4326;MULTIPOLYGON Z (((0 0 0, 1 0 0, 1 1 0, 0 0 0)))` (122 bytes)
pub(super) const MULTIPOLYGON_Z: &str = concat!(
    "01060000a0e6100000", // little-endian, MultiPolygon, flags Z+SRID, SRID 4326
    "0100000001030000800100000004000000000000000000000000000000000000",
    "000000000000000000000000000000f03f000000000000000000000000000000",
    "00000000000000f03f000000000000f03f000000000000000000000000000000",
    "0000000000000000000000000000000000",
);
