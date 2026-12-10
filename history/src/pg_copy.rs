//! PostgreSQL `COPY` TEXT serialization with Web Mercator (EPSG:3857) hex EWKB geometries.

use std::io::{self, Write};

use crate::dedup::{EmittedInterval, Geom};
use crate::power::PowerKind;

/// Standard WGS84 spherical Mercator (EPSG:3857) semi-major radius in meters.
const EARTH_RADIUS_M: f64 = 6_378_137.0;
/// Maximum Web Mercator latitude (~85.05112878° = atan(sinh(pi))).
const MAX_MERCATOR_LAT: f64 = 85.051_128_779_806_59;

/// Little-endian EWKB header: Point (1) | SRID flag (0x20000000), SRID 3857 (0x00000F11).
const EWKB_POINT_3857_HEX: &str = "0101000020110F0000";
/// Little-endian EWKB header: LineString (2) | SRID flag (0x20000000), SRID 3857 (0x00000F11).
const EWKB_LINESTRING_3857_HEX: &str = "0102000020110F0000";

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

pub const LINES_TSV_NAME: &str = "power_line_history.tsv";
pub const POINTS_TSV_NAME: &str = "power_point_history.tsv";

#[derive(Default, Debug, Clone, Copy)]
pub struct EmitCounts {
    pub lines: u64,
    pub points: u64,
}

/// Project WGS84 `(lat_e7, lon_e7)` into EPSG:3857 Web Mercator meters `(x, y)`.
pub fn project_3857(lat_e7: i32, lon_e7: i32) -> (f64, f64) {
    let lon_rad = (f64::from(lon_e7) * 1e-7).to_radians();
    let lat_rad = (f64::from(lat_e7) * 1e-7)
        .clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT)
        .to_radians();
    let x = EARTH_RADIUS_M * lon_rad;
    let y = EARTH_RADIUS_M * lat_rad.tan().asinh();
    (x, y)
}

fn write_hex_bytes<W: Write>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    let mut buf = [0u8; 32];
    for chunk in bytes.chunks(16) {
        for (i, &b) in chunk.iter().enumerate() {
            buf[2 * i] = HEX_UPPER[(b >> 4) as usize];
            buf[2 * i + 1] = HEX_UPPER[(b & 0x0f) as usize];
        }
        w.write_all(&buf[..chunk.len() * 2])?;
    }
    Ok(())
}

fn write_ewkb_point<W: Write>(w: &mut W, lat_e7: i32, lon_e7: i32) -> io::Result<()> {
    let (x, y) = project_3857(lat_e7, lon_e7);
    w.write_all(EWKB_POINT_3857_HEX.as_bytes())?;
    write_hex_bytes(w, &x.to_le_bytes())?;
    write_hex_bytes(w, &y.to_le_bytes())
}

fn write_ewkb_linestring<W: Write>(w: &mut W, pts: &[(i32, i32)]) -> io::Result<()> {
    w.write_all(EWKB_LINESTRING_3857_HEX.as_bytes())?;
    write_hex_bytes(w, &(pts.len() as u32).to_le_bytes())?;
    for &(lat_e7, lon_e7) in pts {
        let (x, y) = project_3857(lat_e7, lon_e7);
        write_hex_bytes(w, &x.to_le_bytes())?;
        write_hex_bytes(w, &y.to_le_bytes())?;
    }
    Ok(())
}

fn write_pg_bool<W: Write>(w: &mut W, v: bool) -> io::Result<()> {
    w.write_all(if v { b"t" } else { b"f" })
}

fn write_pg_opt_i32<W: Write>(w: &mut W, v: Option<i32>) -> io::Result<()> {
    match v {
        Some(n) => write!(w, "{n}"),
        None => w.write_all(b"\\N"),
    }
}

fn write_pg_opt_i64<W: Write>(w: &mut W, v: Option<i64>) -> io::Result<()> {
    match v {
        Some(n) => write!(w, "{n}"),
        None => w.write_all(b"\\N"),
    }
}

fn write_pg_opt_text<W: Write>(w: &mut W, v: Option<&str>) -> io::Result<()> {
    let Some(s) = v else {
        return w.write_all(b"\\N");
    };
    for ch in s.chars() {
        match ch {
            '\\' => w.write_all(b"\\\\")?,
            '\t' => w.write_all(b"\\t")?,
            '\n' => w.write_all(b"\\n")?,
            '\r' => w.write_all(b"\\r")?,
            '\0' => {}
            _ => {
                let mut tmp = [0u8; 4];
                w.write_all(ch.encode_utf8(&mut tmp).as_bytes())?;
            }
        }
    }
    Ok(())
}

/// Pair of buffered writers emitting PostgreSQL `COPY` TSV streams for
/// `power_line_history` and `power_point_history`.
pub struct CopyWriters<WL: Write, WP: Write> {
    pub lines: WL,
    pub points: WP,
}

impl<WL: Write, WP: Write> CopyWriters<WL, WP> {
    pub fn write_interval(
        &mut self,
        iv: &EmittedInterval,
        counts: &mut EmitCounts,
    ) -> io::Result<()> {
        let p = &iv.feature.power;
        match &iv.feature.geom {
            Geom::LineString(pts) => {
                // Columns: kind, construction, disused, max_voltage, is_dc, vf, vt, geom
                self.lines.write_all(p.kind.as_str().as_bytes())?;
                self.lines.write_all(b"\t")?;
                write_pg_bool(&mut self.lines, p.construction)?;
                self.lines.write_all(b"\t")?;
                write_pg_bool(&mut self.lines, p.disused)?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_i32(&mut self.lines, p.max_voltage)?;
                self.lines.write_all(b"\t")?;
                write_pg_bool(&mut self.lines, p.is_dc)?;
                write!(self.lines, "\t{}\t{}\t", iv.vf, iv.vt)?;
                write_ewkb_linestring(&mut self.lines, pts)?;
                self.lines.write_all(b"\n")?;
                counts.lines += 1;
            }
            Geom::Point(lat_e7, lon_e7) => {
                // Columns: kind, substation, construction, disused, max_voltage, is_dc,
                //          fuel, capacity, vf, vt, geom
                let sub = if p.kind == PowerKind::Substation {
                    p.substation.as_deref()
                } else {
                    None
                };
                let is_gen = matches!(p.kind, PowerKind::Plant | PowerKind::Generator);
                let fuel = if is_gen { p.fuel.as_deref() } else { None };
                let cap = if is_gen { p.capacity } else { None };

                self.points.write_all(p.kind.as_str().as_bytes())?;
                self.points.write_all(b"\t")?;
                write_pg_opt_text(&mut self.points, sub)?;
                self.points.write_all(b"\t")?;
                write_pg_bool(&mut self.points, p.construction)?;
                self.points.write_all(b"\t")?;
                write_pg_bool(&mut self.points, p.disused)?;
                self.points.write_all(b"\t")?;
                write_pg_opt_i32(&mut self.points, p.max_voltage)?;
                self.points.write_all(b"\t")?;
                write_pg_bool(&mut self.points, p.is_dc)?;
                self.points.write_all(b"\t")?;
                write_pg_opt_text(&mut self.points, fuel)?;
                self.points.write_all(b"\t")?;
                write_pg_opt_i64(&mut self.points, cap)?;
                write!(self.points, "\t{}\t{}\t", iv.vf, iv.vt)?;
                write_ewkb_point(&mut self.points, *lat_e7, *lon_e7)?;
                self.points.write_all(b"\n")?;
                counts.points += 1;
            }
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.lines.flush()?;
        self.points.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedup::VisualFeature;
    use crate::power::ParsedPower;

    #[test]
    fn projects_origin_and_austin_to_web_mercator() {
        let (x0, y0) = project_3857(0, 0);
        assert!(x0.abs() < 1e-6 && y0.abs() < 1e-6);

        // Austin, TX (30.2672, -97.7431) -> (-10880712.92, 3537942.36)
        let (x, y) = project_3857(302_672_000, -977_431_000);
        assert!((x - (-10_880_712.92)).abs() < 1.0, "x={x}");
        assert!((y - 3_537_942.36).abs() < 1.0, "y={y}");
    }

    #[test]
    fn formats_line_and_point_copy_rows() {
        let mut writers = CopyWriters {
            lines: Vec::new(),
            points: Vec::new(),
        };
        let mut counts = EmitCounts::default();

        let line_iv = EmittedInterval {
            vf: 1_400_000_000,
            vt: 4_102_444_800,
            feature: VisualFeature {
                power: ParsedPower {
                    kind: PowerKind::Line,
                    max_voltage: Some(345_000),
                    is_dc: false,
                    construction: false,
                    disused: false,
                    substation: None,
                    fuel: None,
                    capacity: None,
                },
                geom: Geom::LineString(vec![(0, 0), (10_000_000, 10_000_000)]),
            },
        };
        writers.write_interval(&line_iv, &mut counts).unwrap();

        let plant_iv = EmittedInterval {
            vf: 1_500_000_000,
            vt: 1_600_000_000,
            feature: VisualFeature {
                power: ParsedPower {
                    kind: PowerKind::Plant,
                    max_voltage: None,
                    is_dc: false,
                    construction: true,
                    disused: false,
                    substation: None,
                    fuel: Some("solar".to_string()),
                    capacity: Some(150_000_000),
                },
                geom: Geom::Point(0, 0),
            },
        };
        writers.write_interval(&plant_iv, &mut counts).unwrap();

        assert_eq!(counts.lines, 1);
        assert_eq!(counts.points, 1);

        let line_row = String::from_utf8(writers.lines).unwrap();
        let lcols: Vec<&str> = line_row.trim_end_matches('\n').split('\t').collect();
        assert_eq!(lcols.len(), 8);
        assert_eq!(
            &lcols[..7],
            ["line", "f", "f", "345000", "f", "1400000000", "4102444800"]
        );
        // Header (18 hex chars) + count=2 (8 hex chars) + 2 points * 32 hex chars = 90 hex chars
        assert!(lcols[7].starts_with("0102000020110F000002000000"));
        assert_eq!(lcols[7].len(), 18 + 8 + 2 * 32);

        let point_row = String::from_utf8(writers.points).unwrap();
        let pcols: Vec<&str> = point_row.trim_end_matches('\n').split('\t').collect();
        assert_eq!(pcols.len(), 11);
        assert_eq!(
            &pcols[..10],
            [
                "plant",
                "\\N",
                "t",
                "f",
                "\\N",
                "f",
                "solar",
                "150000000",
                "1500000000",
                "1600000000"
            ]
        );
        // Origin point: header + 16 zero bytes
        assert_eq!(
            pcols[10],
            "0101000020110F000000000000000000000000000000000000"
        );
    }

    #[test]
    fn escapes_pg_copy_special_characters() {
        let mut buf = Vec::new();
        write_pg_opt_text(&mut buf, Some("a\\b\tc\nd\re\0f")).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "a\\\\b\\tc\\nd\\ref");
    }
}
