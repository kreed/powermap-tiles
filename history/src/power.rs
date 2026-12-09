//! OSM power tag normalization mirroring `flex/power.lua` and `sql/03_tile_function.sql`.

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerKind {
    Line,
    Cable,
    Substation,
    Plant,
    Generator,
}

impl PowerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Line => "line",
            Self::Cable => "cable",
            Self::Substation => "substation",
            Self::Plant => "plant",
            Self::Generator => "generator",
        }
    }

    pub fn is_line(self) -> bool {
        matches!(self, Self::Line | Self::Cable)
    }

    pub fn is_area_point(self) -> bool {
        matches!(self, Self::Substation | Self::Plant | Self::Generator)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ParsedPower {
    pub kind: PowerKind,
    pub construction: bool,
    pub disused: bool,
    pub max_voltage: Option<i32>,
    pub is_dc: bool,
    pub fuel: Option<String>,
    pub capacity: Option<i64>,
    pub substation: Option<String>,
}

impl ParsedPower {
    /// Minimum zoom for `power-line` features in the z0-z10 history archive.
    /// Returns `None` if the feature should be dropped (e.g. `<40 kV` distribution).
    pub fn line_minzoom(&self) -> Option<u8> {
        if !self.kind.is_line() {
            return None;
        }
        // Drop known distribution / low-voltage DC lines (<40 kV), while preserving
        // unknown-voltage lines (major lines are often initially mapped as bare `power=line`).
        if let Some(v) = self.max_voltage
            && v < 40_000
        {
            return None;
        }
        if self.is_dc || self.max_voltage.is_some_and(|v| v >= 200_000) {
            Some(0)
        } else {
            Some(5)
        }
    }

    /// Minimum zoom for `power-point` features in the z0-z10 history archive.
    /// Mirrors live `03_tile_function.sql` zoom tiers (z5 / z8 / z10).
    pub fn point_minzoom(&self) -> Option<u8> {
        match self.kind {
            PowerKind::Substation => {
                if self.substation.as_deref() == Some("minor_distribution") {
                    return None;
                }
                if self.is_dc || self.max_voltage.is_some_and(|v| v >= 200_000) {
                    Some(5)
                } else if self.max_voltage.is_some_and(|v| v >= 40_000) {
                    Some(8)
                } else {
                    Some(10)
                }
            }
            PowerKind::Plant => {
                if self.capacity.is_some_and(|c| c > 300_000_000) {
                    Some(5)
                } else if self.capacity.is_some_and(|c| c > 30_000_000) {
                    Some(8)
                } else {
                    Some(10)
                }
            }
            PowerKind::Generator => {
                // Match live web map: solar generators are skipped on the generator symbol layer
                // (utility solar farms are mapped as `power=plant`), and z10 requires >= 1 MW.
                if self.fuel.as_deref() == Some("solar") {
                    return None;
                }
                let eff_cap = self
                    .capacity
                    .unwrap_or_else(|| default_generator_capacity(self.fuel.as_deref()));
                if eff_cap >= 1_000_000 { Some(10) } else { None }
            }
            PowerKind::Line | PowerKind::Cable => None,
        }
    }
}

fn trim_non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

fn normalize_kind(raw: Option<&str>) -> Option<PowerKind> {
    match trim_non_empty(raw)? {
        "line" => Some(PowerKind::Line),
        "cable" => Some(PowerKind::Cable),
        "substation" | "sub_station" | "station" => Some(PowerKind::Substation),
        "plant" => Some(PowerKind::Plant),
        "generator" => Some(PowerKind::Generator),
        _ => None,
    }
}

/// Parse an OSM tag iterator into `ParsedPower` (matching `flex/power.lua`).
pub fn parse_power_tags<'a, I>(tags: I) -> Option<ParsedPower>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut power: Option<&str> = None;
    let mut construction_power: Option<&str> = None;
    let mut construction_tag: Option<&str> = None;
    let mut disused_power: Option<&str> = None;
    let mut disused_tag: Option<&str> = None;
    let mut voltage: Option<&str> = None;
    let mut frequency: Option<&str> = None;
    let mut plant_source: Option<&str> = None;
    let mut gen_source: Option<&str> = None;
    let mut plant_output: Option<&str> = None;
    let mut gen_output: Option<&str> = None;
    let mut capacity_tag: Option<&str> = None;
    let mut substation: Option<&str> = None;

    for (k, v) in tags {
        match k {
            "power" => power = Some(v),
            "construction:power" => construction_power = Some(v),
            "construction" => construction_tag = Some(v),
            "disused:power" => disused_power = Some(v),
            "disused" => disused_tag = Some(v),
            "voltage" => voltage = Some(v),
            "frequency" => frequency = Some(v),
            "plant:source" => plant_source = Some(v),
            "generator:source" => gen_source = Some(v),
            "plant:output:electricity" => plant_output = Some(v),
            "generator:output:electricity" => gen_output = Some(v),
            "capacity" => capacity_tag = Some(v),
            "substation" => substation = Some(v),
            _ => {}
        }
    }

    let (kind, construction, disused) = match power {
        Some("construction") => (
            normalize_kind(construction_power.or(construction_tag))?,
            true,
            false,
        ),
        Some("disused") => (normalize_kind(disused_power.or(disused_tag))?, false, true),
        Some(p) => (normalize_kind(Some(p))?, false, false),
        None if construction_power.is_some() => (normalize_kind(construction_power)?, true, false),
        None if disused_power.is_some() => (normalize_kind(disused_power)?, false, true),
        None => return None,
    };

    // Exclude non-electric plants/generators (heating, biogas-only, etc.)
    if kind == PowerKind::Generator && gen_output == Some("no") {
        return None;
    }
    if kind == PowerKind::Plant && plant_output == Some("no") {
        return None;
    }

    let max_voltage = parse_max_voltage(voltage);
    let is_dc = trim_non_empty(frequency) == Some("0");
    let fuel = parse_fuel(plant_source.or(gen_source));
    let capacity = parse_capacity(plant_output.or(gen_output).or(capacity_tag));

    Some(ParsedPower {
        kind,
        construction,
        disused,
        max_voltage,
        is_dc,
        fuel,
        capacity,
        substation: trim_non_empty(substation).map(str::to_owned),
    })
}

pub fn parse_max_voltage(raw: Option<&str>) -> Option<i32> {
    let raw = raw?;
    let mut seen = HashSet::new();
    let mut max_v: Option<i32> = None;
    for token in raw.split([';', '/']) {
        let Some(cleaned) = trim_non_empty(Some(token)) else {
            continue;
        };
        if let Ok(parsed) = cleaned.parse::<f64>()
            && parsed.is_finite()
        {
            let v = parsed.floor() as i64;
            if v > 0 && v < 20_000_000 && seen.insert(v) {
                let v32 = v as i32;
                max_v = Some(max_v.map_or(v32, |m| m.max(v32)));
            }
        }
    }
    max_v
}

pub fn parse_capacity(raw: Option<&str>) -> Option<i64> {
    let s = trim_non_empty(raw)?;
    let bytes = s.as_bytes();
    let mut num_end = 0;
    let mut seen_dot = false;
    while num_end < bytes.len() {
        let b = bytes[num_end];
        if b.is_ascii_digit() {
            num_end += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
            num_end += 1;
        } else {
            break;
        }
    }
    if num_end == 0 {
        return None;
    }
    let val: f64 = s[..num_end].parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let unit = s[num_end..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "gw" => 1_000_000_000.0,
        "mw" => 1_000_000.0,
        "kw" => 1_000.0,
        "w" => 1.0,
        _ => return None,
    };
    let watts = (val * mult).floor();
    if watts > 0.0 && watts < i64::MAX as f64 {
        Some(watts as i64)
    } else {
        None
    }
}

pub fn parse_fuel(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let primary = raw.split([';', ',']).next()?;
    let lower = trim_non_empty(Some(primary))?.to_ascii_lowercase();
    let normalized = match lower.as_str() {
        "solar" | "photovoltaic" => "solar",
        "wind" => "wind",
        "hydro" | "water" | "tidal" | "wave" => "hydro",
        "nuclear" | "fission" => "nuclear",
        "gas" | "natural_gas" | "lng" | "coal_gas" | "landfill_gas" | "methane" => "gas",
        "coal" | "lignite" | "peat" => "coal",
        "oil" | "fuel_oil" | "heavy_fuel_oil" | "crude_oil" => "oil",
        "diesel" | "gasoil" => "diesel",
        "biomass" | "wood" | "biofuel" | "biomethane" => "biomass",
        "biogas" => "biogas",
        "waste" | "biowaste" => "waste",
        "geothermal" => "geothermal",
        "battery" | "battery_storage" | "storage" | "capacitor" => "battery",
        _ => return None,
    };
    Some(normalized.to_owned())
}

pub fn default_generator_capacity(fuel: Option<&str>) -> i64 {
    match fuel {
        Some("nuclear") => 500_000_000,
        Some("coal") => 100_000_000,
        Some("gas") => 50_000_000,
        Some("oil" | "geothermal") => 10_000_000,
        Some("wind") => 2_000_000,
        Some("hydro" | "biomass" | "biogas" | "waste") => 500_000,
        Some("battery") => 100_000,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_unknown_voltage_lines_drops_distribution() {
        let bare_line = parse_power_tags([("power", "line")]).unwrap();
        assert_eq!(bare_line.line_minzoom(), Some(5));

        let dist_line = parse_power_tags([("power", "line"), ("voltage", "13800")]).unwrap();
        assert_eq!(dist_line.line_minzoom(), None);

        let subtrans = parse_power_tags([("power", "line"), ("voltage", "69000")]).unwrap();
        assert_eq!(subtrans.line_minzoom(), Some(5));

        let bulk = parse_power_tags([("power", "line"), ("voltage", "345000;138000")]).unwrap();
        assert_eq!(bulk.max_voltage, Some(345_000));
        assert_eq!(bulk.line_minzoom(), Some(0));

        let hvdc = parse_power_tags([("power", "cable"), ("frequency", "0")]).unwrap();
        assert!(hvdc.is_dc);
        assert_eq!(hvdc.line_minzoom(), Some(0));

        let rail_dc =
            parse_power_tags([("power", "cable"), ("frequency", "0"), ("voltage", "1500")])
                .unwrap();
        assert_eq!(rail_dc.line_minzoom(), None);
    }

    #[test]
    fn parses_construction_disused_and_capacity() {
        let c = parse_power_tags([("power", "construction"), ("construction", "line")]).unwrap();
        assert_eq!(c.kind, PowerKind::Line);
        assert!(c.construction);
        assert!(!c.disused);

        let plant = parse_power_tags([
            ("power", "plant"),
            ("plant:source", "Solar; Battery"),
            ("plant:output:electricity", "450 MW"),
        ])
        .unwrap();
        assert_eq!(plant.fuel.as_deref(), Some("solar"));
        assert_eq!(plant.capacity, Some(450_000_000));
        assert_eq!(plant.point_minzoom(), Some(5));

        assert!(
            parse_power_tags([("power", "plant"), ("plant:output:electricity", "no")]).is_none()
        );
    }

    #[test]
    fn generator_filters_solar_and_uses_fuel_defaults() {
        let solar_gen =
            parse_power_tags([("power", "generator"), ("generator:source", "solar")]).unwrap();
        assert_eq!(solar_gen.point_minzoom(), None);

        let wind_gen =
            parse_power_tags([("power", "generator"), ("generator:source", "wind")]).unwrap();
        assert_eq!(wind_gen.point_minzoom(), Some(10));

        let hydro_gen =
            parse_power_tags([("power", "generator"), ("generator:source", "hydro")]).unwrap();
        assert_eq!(hydro_gen.point_minzoom(), None);
    }
}
