use std::io::{self, Write};

use crate::dedup::{EmittedInterval, Geom};
use crate::power::PowerKind;

#[derive(Default, Debug, Clone, Copy)]
pub struct EmitCounts {
    pub lines: u64,
    pub points: u64,
}

fn write_coord<W: Write>(w: &mut W, lat_e7: i32, lon_e7: i32) -> io::Result<()> {
    let lon = f64::from(lon_e7) / 1e7;
    let lat = f64::from(lat_e7) / 1e7;
    write!(w, "[{lon:.5},{lat:.5}]")
}

/// Write a single temporally-deduplicated interval as one newline-delimited GeoJSON
/// feature with Tippecanoe layer/minzoom hints.
pub fn write_interval<W: Write>(
    w: &mut W,
    iv: &EmittedInterval,
    counts: &mut EmitCounts,
) -> io::Result<()> {
    let f = &iv.feature;
    let p = &f.power;

    write!(
        w,
        "{{\"type\":\"Feature\",\"tippecanoe\":{{\"layer\":\"{}\",\"minzoom\":{}}},\"properties\":{{\"kind\":\"{}\"",
        f.layer,
        f.minzoom,
        p.kind.as_str()
    )?;
    if let Some(v) = p.max_voltage {
        write!(w, ",\"max_voltage\":{v}")?;
    }
    if p.is_dc {
        write!(w, ",\"is_dc\":true")?;
    }
    if p.construction {
        write!(w, ",\"construction\":true")?;
    }
    if p.disused {
        write!(w, ",\"disused\":true")?;
    }
    if matches!(p.kind, PowerKind::Plant | PowerKind::Generator)
        && let Some(fuel) = &p.fuel
    {
        write!(w, ",\"fuel\":{}", serde_json::to_string(fuel).unwrap())?;
    }
    if let Some(cap) = p.capacity
        && matches!(p.kind, PowerKind::Plant | PowerKind::Generator)
    {
        write!(w, ",\"capacity\":{cap}")?;
    }
    write!(w, ",\"vf\":{},\"vt\":{}}},\"geometry\":", iv.vf, iv.vt)?;

    match &f.geom {
        Geom::Point(lat, lon) => {
            write!(w, "{{\"type\":\"Point\",\"coordinates\":")?;
            write_coord(w, *lat, *lon)?;
            writeln!(w, "}}}}")?;
            counts.points += 1;
        }
        Geom::LineString(pts) => {
            write!(w, "{{\"type\":\"LineString\",\"coordinates\":[")?;
            for (idx, &(lat, lon)) in pts.iter().enumerate() {
                if idx > 0 {
                    write!(w, ",")?;
                }
                write_coord(w, lat, lon)?;
            }
            writeln!(w, "]}}}}")?;
            counts.lines += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedup::VisualFeature;
    use crate::power::ParsedPower;

    #[test]
    fn serializes_valid_line_geojson() {
        let iv = EmittedInterval {
            vf: 1_400_000_000,
            vt: 2_147_483_647,
            feature: VisualFeature {
                layer: "power-line",
                minzoom: 2,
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
                geom: Geom::LineString(vec![
                    (302_672_000, -977_431_000),
                    (303_000_000, -977_000_000),
                ]),
            },
        };
        let mut buf = Vec::new();
        let mut counts = EmitCounts::default();
        write_interval(&mut buf, &iv, &mut counts).unwrap();

        assert_eq!(counts.lines, 1);
        assert_eq!(counts.points, 0);
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed["tippecanoe"]["layer"], "power-line");
        assert_eq!(parsed["tippecanoe"]["minzoom"], 2);
        assert_eq!(parsed["properties"]["max_voltage"], 345_000);
        assert_eq!(parsed["geometry"]["type"], "LineString");
    }

    #[test]
    fn serializes_valid_plant_point_geojson() {
        let iv = EmittedInterval {
            vf: 1_500_000_000,
            vt: 1_600_000_000,
            feature: VisualFeature {
                layer: "power-point",
                minzoom: 5,
                power: ParsedPower {
                    kind: PowerKind::Plant,
                    max_voltage: None,
                    is_dc: false,
                    construction: false,
                    disused: false,
                    substation: None,
                    fuel: Some("solar".to_string()),
                    capacity: Some(150),
                },
                geom: Geom::Point(302_672_000, -977_431_000),
            },
        };
        let mut buf = Vec::new();
        let mut counts = EmitCounts::default();
        write_interval(&mut buf, &iv, &mut counts).unwrap();

        assert_eq!(counts.points, 1);
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed["tippecanoe"]["layer"], "power-point");
        assert_eq!(parsed["properties"]["fuel"], "solar");
        assert_eq!(parsed["properties"]["capacity"], 150);
        assert_eq!(parsed["geometry"]["type"], "Point");
    }
}
