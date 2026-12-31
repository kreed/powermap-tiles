//! OSM power tag normalization mirroring `flex/power.lua` and `sql/03_tile_function.sql`.

use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerKind {
    Line,
    MinorLine,
    Cable,
    MinorCable,
    Substation,
    Switchgear,
    Plant,
    Generator,
    Tower,
    Pole,
    Portal,
    Switch,
    Transformer,
    Compensator,
    Converter,
    Connection,
    Tap,
}

impl PowerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Line => "line",
            Self::MinorLine => "minor_line",
            Self::Cable => "cable",
            Self::MinorCable => "minor_cable",
            Self::Substation => "substation",
            Self::Switchgear => "switchgear",
            Self::Plant => "plant",
            Self::Generator => "generator",
            Self::Tower => "tower",
            Self::Pole => "pole",
            Self::Portal => "portal",
            Self::Switch => "switch",
            Self::Transformer => "transformer",
            Self::Compensator => "compensator",
            Self::Converter => "converter",
            Self::Connection => "connection",
            Self::Tap => "tap",
        }
    }

    pub fn is_line(self) -> bool {
        matches!(
            self,
            Self::Line | Self::MinorLine | Self::Cable | Self::MinorCable
        )
    }

    pub fn is_area_kind(self) -> bool {
        matches!(
            self,
            Self::Substation | Self::Switchgear | Self::Plant | Self::Generator
        )
    }

    pub fn is_equipment(self) -> bool {
        matches!(
            self,
            Self::Tower
                | Self::Pole
                | Self::Portal
                | Self::Switch
                | Self::Transformer
                | Self::Compensator
                | Self::Converter
                | Self::Connection
                | Self::Tap
        )
    }

    pub fn is_point_kind(self) -> bool {
        self.is_area_kind() || self.is_equipment()
    }

    /// Bare OSM nodes (`osm_type = 'N'`) emit all point kinds except substations,
    /// which are imported only from closed ways, multipolygons, and `type=site`
    /// relations (matching `POINT_KINDS` in `flex/power.lua`).
    pub fn is_node_point_kind(self) -> bool {
        self.is_point_kind() && !matches!(self, Self::Substation)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPower {
    pub kind: PowerKind,
    pub line_subtype: Option<String>,
    pub location: Option<String>,
    pub layer: Option<i32>,
    pub construction: bool,
    pub disused: bool,
    pub voltages: Vec<i32>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub frequency: Option<String>,
    pub is_dc: bool,
    pub cables: Option<String>,
    pub circuits: Option<String>,
    pub fuel: Option<String>,
    pub capacity: Option<i64>,
    pub capacity_pretty: Option<String>,
    pub substation: Option<String>,
    pub compensator: Option<String>,
    pub switch: Option<String>,
    pub transformer: Option<String>,
    pub rating: Option<String>,
    pub name: Option<String>,
    pub ref_tag: Option<String>,
    pub refs: BTreeMap<String, String>,
    pub operator: Option<String>,
    pub operator_wikidata: Option<String>,
    pub start_date: Option<String>,
    pub wikidata: Option<String>,
    pub wikipedia: Option<String>,
    pub website: Option<String>,
}

impl ParsedPower {
    /// Whether this feature belongs in `power_point_history` as a rendered point
    /// (area/site label point or equipment).
    pub fn include_in_history_points(&self) -> bool {
        self.kind.is_point_kind()
    }

    /// Whether a bare OSM node (`osm_type = 'N'`) belongs in `power_point_history`.
    pub fn include_in_history_node_points(&self) -> bool {
        self.kind.is_node_point_kind()
    }

    /// Whether a closed way or multipolygon relation belongs in `power_polygon_history`.
    pub fn include_in_history_polygons(&self) -> bool {
        self.kind.is_area_kind()
    }

    /// Whether a closed way or multipolygon relation emits an area or label point
    /// (mirrors `is_area_or_point_feature` in `flex/power.lua`).
    pub fn is_area_or_point_feature(&self) -> bool {
        self.kind.is_area_kind()
            || matches!(self.kind, PowerKind::Converter | PowerKind::Compensator)
            || (self.kind == PowerKind::Transformer
                && self
                    .transformer
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("variable_frequency")))
    }
}

fn trim_non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

fn normalize_kind(raw: Option<&str>) -> Option<PowerKind> {
    match trim_non_empty(raw)? {
        "line" => Some(PowerKind::Line),
        "minor_line" => Some(PowerKind::MinorLine),
        "cable" => Some(PowerKind::Cable),
        "minor_cable" => Some(PowerKind::MinorCable),
        "substation" | "sub_station" | "station" => Some(PowerKind::Substation),
        "switchgear" => Some(PowerKind::Switchgear),
        "plant" => Some(PowerKind::Plant),
        "generator" => Some(PowerKind::Generator),
        "tower" => Some(PowerKind::Tower),
        "pole" => Some(PowerKind::Pole),
        "portal" => Some(PowerKind::Portal),
        "switch" => Some(PowerKind::Switch),
        "transformer" => Some(PowerKind::Transformer),
        "compensator" => Some(PowerKind::Compensator),
        "converter" => Some(PowerKind::Converter),
        "connection" => Some(PowerKind::Connection),
        "tap" => Some(PowerKind::Tap),
        _ => None,
    }
}

fn format_single_voltage(volts: i32) -> String {
    if volts >= 1_000 {
        let kv = f64::from(volts) / 1_000.0;
        let s = format!("{kv:.1}");
        let trimmed = s.strip_suffix(".0").unwrap_or(&s);
        format!("{trimmed} kV")
    } else {
        format!("{volts} V")
    }
}

/// Parse semicolon/slash-delimited voltages into descending unique list, max voltage, and pretty string
/// (matching `flex/power.lua:parse_voltages`).
pub fn parse_voltages(raw: Option<&str>) -> (Vec<i32>, Option<i32>, Option<String>) {
    let Some(raw) = raw else {
        return (Vec::new(), None, None);
    };
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for token in raw.split([';', '/']) {
        let Some(cleaned) = trim_non_empty(Some(token)) else {
            continue;
        };
        if let Ok(parsed) = cleaned.parse::<f64>()
            && parsed.is_finite()
        {
            let v = parsed.floor() as i64;
            if v > 0 && v < 20_000_000 && seen.insert(v) {
                list.push(v as i32);
            }
        }
    }
    if list.is_empty() {
        return (Vec::new(), None, None);
    }
    list.sort_unstable_by(|a, b| b.cmp(a));
    let max_v = list[0];
    let pretty = list
        .iter()
        .map(|&v| format_single_voltage(v))
        .collect::<Vec<_>>()
        .join("; ");
    (list, Some(max_v), Some(pretty))
}

fn format_capacity(watts: i64) -> String {
    if watts >= 1_000_000_000 {
        let s = format!("{:.2}", watts as f64 / 1_000_000_000.0);
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed} GW")
    } else if watts >= 1_000_000 {
        let s = format!("{:.2}", watts as f64 / 1_000_000.0);
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed} MW")
    } else if watts >= 1_000 {
        let s = format!("{:.1}", watts as f64 / 1_000.0);
        let trimmed = s.strip_suffix(".0").unwrap_or(&s);
        format!("{trimmed} kW")
    } else {
        format!("{watts} W")
    }
}

pub fn parse_capacity(raw: Option<&str>) -> (Option<i64>, Option<String>) {
    let Some(s) = trim_non_empty(raw) else {
        return (None, None);
    };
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
        return (None, None);
    }
    let Ok(val) = s[..num_end].parse::<f64>() else {
        return (None, None);
    };
    if !val.is_finite() || val <= 0.0 {
        return (None, None);
    }
    let unit = s[num_end..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "gw" => 1_000_000_000.0,
        "mw" => 1_000_000.0,
        "kw" => 1_000.0,
        "w" => 1.0,
        _ => return (None, None),
    };
    let watts = (val * mult).floor();
    if watts > 0.0 && watts < i64::MAX as f64 {
        let w = watts as i64;
        (Some(w), Some(format_capacity(w)))
    } else {
        (None, None)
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
        _ => return Some(lower),
    };
    Some(normalized.to_owned())
}

fn parse_layer(raw: Option<&str>) -> Option<i32> {
    let s = trim_non_empty(raw)?;
    let n = s.parse::<i32>().ok()?;
    (-5..=5).contains(&n).then_some(n)
}

fn parse_operator(full: Option<&str>, short: Option<&str>) -> Option<String> {
    let full = trim_non_empty(full);
    let short = trim_non_empty(short);
    if let Some(s) = short
        && full.is_none_or(|f| !f.contains(';') && !s.contains(';'))
    {
        return Some(s.to_owned());
    }
    full.map(str::to_owned)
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
    let mut line_subtype: Option<&str> = None;
    let mut location: Option<&str> = None;
    let mut layer: Option<&str> = None;
    let mut voltage: Option<&str> = None;
    let mut voltage_primary: Option<&str> = None;
    let mut voltage_secondary: Option<&str> = None;
    let mut voltage_tertiary: Option<&str> = None;
    let mut frequency: Option<&str> = None;
    let mut cables: Option<&str> = None;
    let mut circuits: Option<&str> = None;
    let mut plant_source: Option<&str> = None;
    let mut gen_source: Option<&str> = None;
    let mut plant_output: Option<&str> = None;
    let mut gen_output: Option<&str> = None;
    let mut capacity_tag: Option<&str> = None;
    let mut substation: Option<&str> = None;
    let mut compensator: Option<&str> = None;
    let mut switch_tag: Option<&str> = None;
    let mut transformer: Option<&str> = None;
    let mut rating: Option<&str> = None;
    let mut name: Option<&str> = None;
    let mut ref_tag: Option<&str> = None;
    let mut refs: BTreeMap<String, String> = BTreeMap::new();
    let mut operator: Option<&str> = None;
    let mut operator_short: Option<&str> = None;
    let mut operator_wikidata: Option<&str> = None;
    let mut start_date: Option<&str> = None;
    let mut wikidata: Option<&str> = None;
    let mut wikipedia: Option<&str> = None;
    let mut website: Option<&str> = None;

    for (k, v) in tags {
        match k {
            "power" => power = Some(v),
            "construction:power" => construction_power = Some(v),
            "construction" => construction_tag = Some(v),
            "disused:power" => disused_power = Some(v),
            "disused" => disused_tag = Some(v),
            "line" => line_subtype = Some(v),
            "location" => location = Some(v),
            "layer" => layer = Some(v),
            "voltage" => voltage = Some(v),
            "voltage:primary" => voltage_primary = Some(v),
            "voltage:secondary" => voltage_secondary = Some(v),
            "voltage:tertiary" => voltage_tertiary = Some(v),
            "frequency" => frequency = Some(v),
            "cables" => cables = Some(v),
            "circuits" => circuits = Some(v),
            "plant:source" => plant_source = Some(v),
            "generator:source" => gen_source = Some(v),
            "plant:output:electricity" => plant_output = Some(v),
            "generator:output:electricity" => gen_output = Some(v),
            "capacity" => capacity_tag = Some(v),
            "substation" => substation = Some(v),
            "compensator" => compensator = Some(v),
            "switch" => switch_tag = Some(v),
            "transformer" => transformer = Some(v),
            "rating" => rating = Some(v),
            "name" => name = Some(v),
            "ref" => ref_tag = Some(v),
            "operator" => operator = Some(v),
            "operator:short" => operator_short = Some(v),
            "operator:wikidata" => operator_wikidata = Some(v),
            "start_date" => start_date = Some(v),
            "wikidata" => wikidata = Some(v),
            "wikipedia" => wikipedia = Some(v),
            "website" => website = Some(v),
            _ if k.starts_with("ref:") => {
                if let Some(suffix) = k.strip_prefix("ref:")
                    && !suffix.is_empty()
                    && let Some(val) = trim_non_empty(Some(v))
                {
                    refs.insert(suffix.to_owned(), val.to_owned());
                }
            }
            _ => {}
        }
    }

    let (mut kind, construction, disused) = match power {
        Some("construction") => (
            normalize_kind(construction_power.or(construction_tag))?,
            true,
            false,
        ),
        Some("disused") => (normalize_kind(disused_power.or(disused_tag))?, false, true),
        Some(p) => (
            normalize_kind(Some(p))?,
            false,
            trim_non_empty(disused_tag) == Some("yes"),
        ),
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

    let combined_voltage: Option<String> = if kind.is_point_kind() {
        let parts: Vec<&str> = [
            voltage,
            voltage_primary,
            voltage_secondary,
            voltage_tertiary,
        ]
        .into_iter()
        .filter_map(trim_non_empty)
        .collect();
        (!parts.is_empty()).then(|| parts.join(";"))
    } else {
        trim_non_empty(voltage).map(str::to_owned)
    };
    let (voltages, max_voltage, voltage_pretty) = parse_voltages(combined_voltage.as_deref());
    // Match flex/power.lua: normalize lines/cables across the 40 kV threshold.
    if kind == PowerKind::Line && max_voltage.is_some_and(|v| v < 40_000) {
        kind = PowerKind::MinorLine;
    } else if kind == PowerKind::Cable && max_voltage.is_some_and(|v| v < 40_000) {
        kind = PowerKind::MinorCable;
    } else if kind == PowerKind::MinorLine && max_voltage.is_some_and(|v| v >= 40_000) {
        kind = PowerKind::Line;
    } else if kind == PowerKind::MinorCable && max_voltage.is_some_and(|v| v >= 40_000) {
        kind = PowerKind::Cable;
    }

    let frequency_trimmed = trim_non_empty(frequency).map(str::to_owned);
    let is_dc = kind != PowerKind::Portal && frequency_trimmed.as_deref() == Some("0");
    let fuel = parse_fuel(plant_source.or(gen_source));
    let (capacity, capacity_pretty) = parse_capacity(plant_output.or(gen_output).or(capacity_tag));

    Some(ParsedPower {
        kind,
        line_subtype: trim_non_empty(line_subtype).map(str::to_owned),
        location: trim_non_empty(location).map(str::to_owned),
        layer: parse_layer(layer),
        construction,
        disused,
        voltages,
        max_voltage,
        voltage_pretty,
        frequency: frequency_trimmed,
        is_dc,
        cables: trim_non_empty(cables).map(str::to_owned),
        circuits: trim_non_empty(circuits).map(str::to_owned),
        fuel,
        capacity,
        capacity_pretty,
        substation: trim_non_empty(substation).map(str::to_owned),
        compensator: trim_non_empty(compensator).map(str::to_owned),
        switch: trim_non_empty(switch_tag).map(str::to_owned),
        transformer: trim_non_empty(transformer).map(str::to_owned),
        rating: trim_non_empty(rating).map(str::to_owned),
        name: trim_non_empty(name).map(str::to_owned),
        ref_tag: trim_non_empty(ref_tag).map(str::to_owned),
        refs,
        operator: parse_operator(operator, operator_short),
        operator_wikidata: trim_non_empty(operator_wikidata).map(str::to_owned),
        start_date: trim_non_empty(start_date).map(str::to_owned),
        wikidata: trim_non_empty(wikidata).map(str::to_owned),
        wikipedia: trim_non_empty(wikipedia).map(str::to_owned),
        website: trim_non_empty(website).map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lines_equipment_and_demotes_distribution() {
        let dist_line = parse_power_tags([("power", "line"), ("voltage", "13800")]).unwrap();
        assert_eq!(dist_line.kind, PowerKind::MinorLine);

        let dist_cable = parse_power_tags([("power", "cable"), ("voltage", "13800")]).unwrap();
        assert_eq!(dist_cable.kind, PowerKind::MinorCable);

        let promoted_line =
            parse_power_tags([("power", "minor_line"), ("voltage", "115000")]).unwrap();
        assert_eq!(promoted_line.kind, PowerKind::Line);

        let boundary_minor =
            parse_power_tags([("power", "minor_line"), ("voltage", "40000")]).unwrap();
        assert_eq!(boundary_minor.kind, PowerKind::Line);

        let below_boundary_minor =
            parse_power_tags([("power", "minor_line"), ("voltage", "39999")]).unwrap();
        assert_eq!(below_boundary_minor.kind, PowerKind::MinorLine);

        let promoted_cable =
            parse_power_tags([("power", "minor_cable"), ("voltage", "69000")]).unwrap();
        assert_eq!(promoted_cable.kind, PowerKind::Cable);

        let untagged_minor = parse_power_tags([("power", "minor_line")]).unwrap();
        assert_eq!(untagged_minor.kind, PowerKind::MinorLine);

        let untagged_minor_cable = parse_power_tags([("power", "minor_cable")]).unwrap();
        assert_eq!(untagged_minor_cable.kind, PowerKind::MinorCable);

        let bulk = parse_power_tags([
            ("power", "line"),
            ("voltage", "138000;345000;138000"),
            ("circuits", "2"),
            ("cables", "6"),
        ])
        .unwrap();
        assert_eq!(bulk.voltages, vec![345_000, 138_000]);
        assert_eq!(bulk.max_voltage, Some(345_000));
        assert_eq!(bulk.voltage_pretty.as_deref(), Some("345 kV; 138 kV"));

        for eq in [
            "tower",
            "pole",
            "portal",
            "switch",
            "transformer",
            "compensator",
            "converter",
            "connection",
            "tap",
        ] {
            let parsed = parse_power_tags([("power", eq)]).unwrap();
            assert!(parsed.kind.is_equipment());
            assert!(parsed.include_in_history_points());
            assert!(!parsed.include_in_history_polygons());
        }

        let vft = parse_power_tags([
            ("power", "transformer"),
            ("transformer", "variable_frequency"),
        ])
        .unwrap();
        assert_eq!(vft.kind, PowerKind::Transformer);
        assert_eq!(vft.transformer.as_deref(), Some("variable_frequency"));

        let comp = parse_power_tags([
            ("power", "compensator"),
            ("compensator", "synchronous_condenser"),
            ("rating", "50 Mvar"),
        ])
        .unwrap();
        assert_eq!(comp.kind, PowerKind::Compensator);
        assert_eq!(comp.compensator.as_deref(), Some("synchronous_condenser"));
        assert_eq!(comp.rating.as_deref(), Some("50 Mvar"));

        let xfmr = parse_power_tags([
            ("power", "transformer"),
            ("transformer", "main"),
            ("voltage:primary", "230000"),
            ("voltage:secondary", "115000"),
            ("rating", "150 MVA"),
        ])
        .unwrap();
        assert_eq!(xfmr.kind, PowerKind::Transformer);
        assert_eq!(xfmr.transformer.as_deref(), Some("main"));
        assert_eq!(xfmr.max_voltage, Some(230_000));
        assert_eq!(xfmr.voltage_pretty.as_deref(), Some("230 kV; 115 kV"));
        assert_eq!(xfmr.rating.as_deref(), Some("150 MVA"));

        let breaker =
            parse_power_tags([("power", "switch"), ("switch", "circuit_breaker")]).unwrap();
        assert_eq!(breaker.kind, PowerKind::Switch);
        assert_eq!(breaker.switch.as_deref(), Some("circuit_breaker"));

        let disused_flag = parse_power_tags([("power", "line"), ("disused", "yes")]).unwrap();
        assert_eq!(disused_flag.kind, PowerKind::Line);
        assert!(disused_flag.disused);
    }

    #[test]
    fn parses_inspector_metadata_and_preserves_unlisted_fuel() {
        let plant = parse_power_tags([
            ("power", "plant"),
            ("name", "Horizon Osmotic"),
            ("plant:source", "Osmotic"),
            ("plant:output:electricity", "1450 MW"),
            ("operator", "Horizon Energy Corporation"),
            ("operator:short", "HEC"),
            ("ref:US:EIA", "65308"),
            ("wikidata", "Q12345"),
        ])
        .unwrap();
        assert_eq!(plant.name.as_deref(), Some("Horizon Osmotic"));
        assert_eq!(plant.fuel.as_deref(), Some("osmotic"));
        assert_eq!(plant.capacity, Some(1_450_000_000));
        assert_eq!(plant.capacity_pretty.as_deref(), Some("1.45 GW"));
        assert_eq!(plant.operator.as_deref(), Some("HEC"));
        assert_eq!(plant.refs.get("US:EIA").map(String::as_str), Some("65308"));
    }

    #[test]
    fn all_generators_include_points_and_polygons() {
        for fuel in ["solar", "wind", "gas"] {
            let parsed =
                parse_power_tags([("power", "generator"), ("generator:source", fuel)]).unwrap();
            assert!(parsed.include_in_history_points(), "fuel={fuel}");
            assert!(parsed.include_in_history_node_points(), "fuel={fuel}");
            assert!(parsed.include_in_history_polygons(), "fuel={fuel}");
        }
    }

    #[test]
    fn node_substations_excluded_while_area_substations_kept() {
        let sub = parse_power_tags([("power", "substation"), ("voltage", "230000")]).unwrap();
        assert!(!sub.include_in_history_node_points());
        assert!(sub.include_in_history_points());
        assert!(sub.include_in_history_polygons());

        let plant = parse_power_tags([("power", "plant"), ("plant:source", "solar")]).unwrap();
        assert!(plant.include_in_history_node_points());

        let sg = parse_power_tags([("power", "switchgear"), ("voltage", "138000")]).unwrap();
        assert_eq!(sg.kind, PowerKind::Switchgear);
        assert!(sg.include_in_history_node_points());
        assert!(sg.include_in_history_points());
        assert!(sg.include_in_history_polygons());
    }

    #[test]
    fn parses_valid_layer_integers_and_rejects_out_of_range() {
        assert_eq!(
            parse_power_tags([("power", "line"), ("layer", "1")])
                .unwrap()
                .layer,
            Some(1)
        );
        assert_eq!(
            parse_power_tags([("power", "line"), ("layer", " -2 ")])
                .unwrap()
                .layer,
            Some(-2)
        );
        assert_eq!(
            parse_power_tags([("power", "line"), ("layer", "+5")])
                .unwrap()
                .layer,
            Some(5)
        );
        assert_eq!(
            parse_power_tags([("power", "line"), ("layer", "6")])
                .unwrap()
                .layer,
            None
        );
        assert_eq!(
            parse_power_tags([("power", "line"), ("layer", "1.5")])
                .unwrap()
                .layer,
            None
        );
    }
}
