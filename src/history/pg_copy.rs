//! PostgreSQL `COPY` TEXT serialization with Web Mercator (EPSG:3857) hex EWKB geometries.

use std::collections::BTreeMap;
use std::io::{self, Write};

use super::dedup::{EmittedInterval, Geom};
use super::power::{ParsedPower, PowerKind};

/// Standard WGS84 spherical Mercator (EPSG:3857) semi-major radius in meters.
const EARTH_RADIUS_M: f64 = 6_378_137.0;
/// Maximum Web Mercator latitude (~85.05112878° = atan(sinh(pi))).
const MAX_MERCATOR_LAT: f64 = 85.051_128_779_806_59;

/// Little-endian EWKB headers with SRID 3857 (0x20000000 | type, SRID 0x00000F11).
const EWKB_POINT_3857_HEX: &str = "0101000020110F0000";
const EWKB_LINESTRING_3857_HEX: &str = "0102000020110F0000";
const EWKB_POLYGON_3857_HEX: &str = "0103000020110F0000";
const EWKB_MULTILINESTRING_3857_HEX: &str = "0105000020110F0000";
/// Child LineString header inside MultiLineString (no SRID flag).
const EWKB_LINESTRING_CHILD_HEX: &str = "0102000000";

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

pub const LINES_TSV_NAME: &str = "power_line_history.tsv";
pub const POINTS_TSV_NAME: &str = "power_point_history.tsv";
pub const POLYGONS_TSV_NAME: &str = "power_polygon_history.tsv";

#[derive(Default, Debug, Clone, Copy)]
pub struct EmitCounts {
    pub lines: u64,
    pub points: u64,
    pub polygons: u64,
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

fn write_ewkb_points<W: Write>(w: &mut W, pts: &[(i32, i32)]) -> io::Result<()> {
    for &(lat_e7, lon_e7) in pts {
        let (x, y) = project_3857(lat_e7, lon_e7);
        write_hex_bytes(w, &x.to_le_bytes())?;
        write_hex_bytes(w, &y.to_le_bytes())?;
    }
    Ok(())
}

fn write_ewkb_linestring<W: Write>(w: &mut W, pts: &[(i32, i32)]) -> io::Result<()> {
    w.write_all(EWKB_LINESTRING_3857_HEX.as_bytes())?;
    write_hex_bytes(w, &(pts.len() as u32).to_le_bytes())?;
    write_ewkb_points(w, pts)
}

fn write_ewkb_polygon<W: Write>(w: &mut W, ring: &[(i32, i32)]) -> io::Result<()> {
    let needs_close = ring.first() != ring.last();
    let count = ring.len() + usize::from(needs_close);
    w.write_all(EWKB_POLYGON_3857_HEX.as_bytes())?;
    write_hex_bytes(w, &1u32.to_le_bytes())?;
    write_hex_bytes(w, &(count as u32).to_le_bytes())?;
    write_ewkb_points(w, ring)?;
    if needs_close && let Some(&(lat_e7, lon_e7)) = ring.first() {
        let (x, y) = project_3857(lat_e7, lon_e7);
        write_hex_bytes(w, &x.to_le_bytes())?;
        write_hex_bytes(w, &y.to_le_bytes())?;
    }
    Ok(())
}

fn write_ewkb_multilinestring<W: Write>(w: &mut W, lines: &[Vec<(i32, i32)>]) -> io::Result<()> {
    w.write_all(EWKB_MULTILINESTRING_3857_HEX.as_bytes())?;
    write_hex_bytes(w, &(lines.len() as u32).to_le_bytes())?;
    for pts in lines {
        w.write_all(EWKB_LINESTRING_CHILD_HEX.as_bytes())?;
        write_hex_bytes(w, &(pts.len() as u32).to_le_bytes())?;
        write_ewkb_points(w, pts)?;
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

fn write_pg_int4_array<W: Write>(w: &mut W, vals: &[i32]) -> io::Result<()> {
    w.write_all(b"{")?;
    for (i, &v) in vals.iter().enumerate() {
        if i > 0 {
            w.write_all(b",")?;
        }
        write!(w, "{v}")?;
    }
    w.write_all(b"}")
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

fn json_escape(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn format_refs_json(refs: &BTreeMap<String, String>) -> Option<String> {
    if refs.is_empty() {
        return None;
    }
    let mut out = String::from("{");
    for (i, (k, v)) in refs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_escape(k, &mut out);
        out.push(':');
        json_escape(v, &mut out);
    }
    out.push('}');
    Some(out)
}

/// Triple of buffered writers emitting PostgreSQL `COPY` TSV streams for
/// `power_line_history`, `power_point_history`, and `power_polygon_history`.
pub struct CopyWriters<WL: Write, WP: Write, WG: Write> {
    pub lines: WL,
    pub points: WP,
    pub polygons: WG,
}

impl<WL: Write, WP: Write, WG: Write> CopyWriters<WL, WP, WG> {
    fn write_point_row(
        &mut self,
        osm_type: char,
        osm_id: i64,
        iv: &EmittedInterval,
        coord: (i32, i32),
    ) -> io::Result<()> {
        let p = &iv.feature.power;
        let sub = if p.kind == PowerKind::Substation {
            p.substation.as_deref()
        } else {
            None
        };
        let comp = if p.kind == PowerKind::Compensator {
            p.compensator.as_deref()
        } else {
            None
        };
        let sw = if p.kind == PowerKind::Switch {
            p.switch.as_deref()
        } else {
            None
        };
        let xfmr = if p.kind == PowerKind::Transformer {
            p.transformer.as_deref()
        } else {
            None
        };
        let rating = if matches!(
            p.kind,
            PowerKind::Transformer | PowerKind::Compensator | PowerKind::Converter
        ) {
            p.rating.as_deref()
        } else {
            None
        };
        let is_gen = matches!(p.kind, PowerKind::Plant | PowerKind::Generator);
        let fuel = if is_gen { p.fuel.as_deref() } else { None };
        let cap = if is_gen { p.capacity } else { None };
        let cap_pretty = if is_gen {
            p.capacity_pretty.as_deref()
        } else {
            None
        };
        let refs_json = format_refs_json(&p.refs);

        // Columns: osm_type, osm_id, kind, substation, compensator, switch, transformer, rating,
        //          location, construction, disused,
        //          max_voltage, voltage_pretty, frequency, is_dc,
        //          fuel, capacity, capacity_pretty,
        //          name, ref, refs, operator, operator_wikidata, start_date, wikidata, wikipedia, website,
        //          vf, vt, geom
        write!(self.points, "{osm_type}\t{osm_id}\t{}\t", p.kind.as_str())?;
        write_pg_opt_text(&mut self.points, sub)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, comp)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, sw)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, xfmr)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, rating)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.location.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_bool(&mut self.points, p.construction)?;
        self.points.write_all(b"\t")?;
        write_pg_bool(&mut self.points, p.disused)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_i32(&mut self.points, p.max_voltage)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.voltage_pretty.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.frequency.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_bool(&mut self.points, p.is_dc)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, fuel)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_i64(&mut self.points, cap)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, cap_pretty)?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.name.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.ref_tag.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, refs_json.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.operator.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.operator_wikidata.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.start_date.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.wikidata.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.wikipedia.as_deref())?;
        self.points.write_all(b"\t")?;
        write_pg_opt_text(&mut self.points, p.website.as_deref())?;
        write!(self.points, "\t{}\t{}\t", iv.vf, iv.vt)?;
        write_ewkb_point(&mut self.points, coord.0, coord.1)?;
        self.points.write_all(b"\n")
    }

    fn write_polygon_prefix(
        &mut self,
        osm_type: char,
        osm_id: i64,
        p: &ParsedPower,
        vf: u32,
        vt: u32,
    ) -> io::Result<()> {
        let sub = if p.kind == PowerKind::Substation {
            p.substation.as_deref()
        } else {
            None
        };
        let fuel = if matches!(p.kind, PowerKind::Plant | PowerKind::Generator) {
            p.fuel.as_deref()
        } else {
            None
        };
        // Columns: osm_type, osm_id, kind, substation, fuel, construction, disused, vf, vt, geom
        write!(self.polygons, "{osm_type}\t{osm_id}\t{}\t", p.kind.as_str())?;
        write_pg_opt_text(&mut self.polygons, sub)?;
        self.polygons.write_all(b"\t")?;
        write_pg_opt_text(&mut self.polygons, fuel)?;
        self.polygons.write_all(b"\t")?;
        write_pg_bool(&mut self.polygons, p.construction)?;
        self.polygons.write_all(b"\t")?;
        write_pg_bool(&mut self.polygons, p.disused)?;
        write!(self.polygons, "\t{vf}\t{vt}\t")
    }

    pub fn write_interval(
        &mut self,
        osm_type: char,
        osm_id: i64,
        iv: &EmittedInterval,
        counts: &mut EmitCounts,
    ) -> io::Result<()> {
        let p = &iv.feature.power;
        match &iv.feature.geom {
            Geom::LineString(pts) => {
                let refs_json = format_refs_json(&p.refs);
                // Columns: osm_id, kind, line_subtype, location, layer, construction, disused,
                //          voltages, max_voltage, voltage_pretty, frequency, is_dc,
                //          cables, circuits, name, ref, refs,
                //          operator, operator_wikidata, start_date, wikidata, wikipedia, website,
                //          vf, vt, geom
                write!(self.lines, "{osm_id}\t{}\t", p.kind.as_str())?;
                write_pg_opt_text(&mut self.lines, p.line_subtype.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.location.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_i32(&mut self.lines, p.layer)?;
                self.lines.write_all(b"\t")?;
                write_pg_bool(&mut self.lines, p.construction)?;
                self.lines.write_all(b"\t")?;
                write_pg_bool(&mut self.lines, p.disused)?;
                self.lines.write_all(b"\t")?;
                write_pg_int4_array(&mut self.lines, &p.voltages)?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_i32(&mut self.lines, p.max_voltage)?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.voltage_pretty.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.frequency.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_bool(&mut self.lines, p.is_dc)?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.cables.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.circuits.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.name.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.ref_tag.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, refs_json.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.operator.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.operator_wikidata.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.start_date.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.wikidata.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.wikipedia.as_deref())?;
                self.lines.write_all(b"\t")?;
                write_pg_opt_text(&mut self.lines, p.website.as_deref())?;
                write!(self.lines, "\t{}\t{}\t", iv.vf, iv.vt)?;
                write_ewkb_linestring(&mut self.lines, pts)?;
                self.lines.write_all(b"\n")?;
                counts.lines += 1;
            }
            Geom::Point(lat_e7, lon_e7) => {
                self.write_point_row(osm_type, osm_id, iv, (*lat_e7, *lon_e7))?;
                counts.points += 1;
            }
            Geom::AreaWay {
                label,
                ring,
                emit_point,
                emit_polygon,
            } => {
                if *emit_point || *emit_polygon {
                    // Always emit matching point row when polygon is emitted so polygon->point
                    // metadata joins succeed (solar generator points are filtered out of power-point MVT).
                    self.write_point_row(osm_type, osm_id, iv, *label)?;
                    counts.points += 1;
                }
                if *emit_polygon {
                    self.write_polygon_prefix(osm_type, osm_id, p, iv.vf, iv.vt)?;
                    write_ewkb_polygon(&mut self.polygons, ring)?;
                    self.polygons.write_all(b"\n")?;
                    counts.polygons += 1;
                }
            }
            Geom::AreaRelation {
                label,
                rings,
                emit_point,
                emit_polygon,
            } => {
                if *emit_point || *emit_polygon {
                    self.write_point_row(osm_type, osm_id, iv, *label)?;
                    counts.points += 1;
                }
                if *emit_polygon && !rings.is_empty() {
                    self.write_polygon_prefix(osm_type, osm_id, p, iv.vf, iv.vt)?;
                    write_ewkb_multilinestring(&mut self.polygons, rings)?;
                    self.polygons.write_all(b"\n")?;
                    counts.polygons += 1;
                }
            }
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.lines.flush()?;
        self.points.flush()?;
        self.polygons.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::super::dedup::VisualFeature;
    use super::super::power::parse_power_tags;
    use super::*;

    #[test]
    fn projects_origin_and_austin_to_web_mercator() {
        let (x0, y0) = project_3857(0, 0);
        assert!(x0.abs() < 1e-6 && y0.abs() < 1e-6);

        let (x, y) = project_3857(302_672_000, -977_431_000);
        assert!((x - (-10_880_712.92)).abs() < 1.0, "x={x}");
        assert!((y - 3_537_942.36).abs() < 1.0, "y={y}");
    }

    #[test]
    fn formats_line_point_and_polygon_copy_rows() {
        let mut writers = CopyWriters {
            lines: Vec::new(),
            points: Vec::new(),
            polygons: Vec::new(),
        };
        let mut counts = EmitCounts::default();

        let line_iv = EmittedInterval {
            vf: 1_400_000_000,
            vt: 4_102_444_800,
            feature: VisualFeature {
                power: parse_power_tags([
                    ("power", "line"),
                    ("layer", "1"),
                    ("voltage", "345000;138000"),
                    ("circuits", "2"),
                    ("cables", "6"),
                    ("operator", "Oncor"),
                    ("ref:US:EIA", "123"),
                    ("start_date", "1985"),
                ])
                .unwrap(),
                geom: Geom::LineString(vec![(0, 0), (10_000_000, 10_000_000)]),
            },
        };
        writers
            .write_interval('W', 42, &line_iv, &mut counts)
            .unwrap();

        let poly_iv = EmittedInterval {
            vf: 1_500_000_000,
            vt: 1_600_000_000,
            feature: VisualFeature {
                power: parse_power_tags([
                    ("power", "construction"),
                    ("construction", "plant"),
                    ("name", "Solar Park"),
                    ("location", "outdoor"),
                    ("start_date", "2024-06"),
                    ("plant:source", "solar"),
                    ("plant:output:electricity", "150 MW"),
                ])
                .unwrap(),
                geom: Geom::AreaWay {
                    label: (0, 0),
                    ring: vec![(0, 0), (0, 1000), (1000, 1000), (0, 0)],
                    emit_point: true,
                    emit_polygon: true,
                },
            },
        };
        writers
            .write_interval('W', 99, &poly_iv, &mut counts)
            .unwrap();

        assert_eq!(counts.lines, 1);
        assert_eq!(counts.points, 1);
        assert_eq!(counts.polygons, 1);

        let line_row = String::from_utf8(writers.lines).unwrap();
        let lcols: Vec<&str> = line_row.trim_end_matches('\n').split('\t').collect();
        assert_eq!(lcols.len(), 26);
        assert_eq!(lcols[0], "42");
        assert_eq!(lcols[1], "line");
        assert_eq!(lcols[4], "1");
        assert_eq!(lcols[7], "{345000,138000}");
        assert_eq!(lcols[8], "345000");
        assert_eq!(lcols[9], "345 kV; 138 kV");
        assert_eq!(lcols[12], "6");
        assert_eq!(lcols[13], "2");
        assert_eq!(lcols[16], "{\"US:EIA\":\"123\"}");
        assert_eq!(lcols[17], "Oncor");
        assert_eq!(lcols[19], "1985");
        assert!(lcols[25].starts_with("0102000020110F000002000000"));

        let point_row = String::from_utf8(writers.points).unwrap();
        let pcols: Vec<&str> = point_row.trim_end_matches('\n').split('\t').collect();
        assert_eq!(pcols.len(), 30);
        assert_eq!(pcols[0], "W");
        assert_eq!(pcols[1], "99");
        assert_eq!(pcols[2], "plant");
        assert_eq!(pcols[8], "outdoor");
        assert_eq!(pcols[9], "t");
        assert_eq!(pcols[15], "solar");
        assert_eq!(pcols[16], "150000000");
        assert_eq!(pcols[17], "150 MW");
        assert_eq!(pcols[18], "Solar Park");
        assert_eq!(pcols[23], "2024-06");

        let poly_row = String::from_utf8(writers.polygons).unwrap();
        let gcols: Vec<&str> = poly_row.trim_end_matches('\n').split('\t').collect();
        assert_eq!(gcols.len(), 10);
        assert_eq!(gcols[0], "W");
        assert_eq!(gcols[1], "99");
        assert_eq!(gcols[2], "plant");
        assert!(gcols[9].starts_with("0103000020110F00000100000004000000"));
    }

    #[test]
    fn escapes_pg_copy_and_json_special_characters() {
        let mut buf = Vec::new();
        write_pg_opt_text(&mut buf, Some("a\\b\tc\nd\re\0f")).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "a\\\\b\\tc\\nd\\ref");

        let mut refs = BTreeMap::new();
        refs.insert("a\"b".to_owned(), "c\\d\ne".to_owned());
        assert_eq!(
            format_refs_json(&refs).as_deref(),
            Some("{\"a\\\"b\":\"c\\\\d\\ne\"}")
        );
    }
}
