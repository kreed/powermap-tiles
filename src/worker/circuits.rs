use std::collections::{HashMap, HashSet};

use super::grids::{CORE_MIN_VOLTAGE, Dsu, LineFreq};

/// Four-type atomic circuit classification produced by Stage 1:
/// - `MappedCircuit`: explicit OSM `power=circuit` / `route=power` relation
/// - `SyntheticCircuit`: inferred inter-substation circuit over unmapped ways
/// - `SyntheticBusFine`: electrical bus island inside a finely mapped substation
/// - `SyntheticBusCoarse`: implicit single bus bridging a coarsely mapped substation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SolvedCircuitKind {
    MappedCircuit,
    SyntheticCircuit,
    SyntheticBusFine,
    SyntheticBusCoarse,
}

impl SolvedCircuitKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MappedCircuit => "mapped_circuit",
            Self::SyntheticCircuit => "synthetic_circuit",
            Self::SyntheticBusFine => "synthetic_bus_fine",
            Self::SyntheticBusCoarse => "synthetic_bus_coarse",
        }
    }

    pub fn is_synthetic(self) -> bool {
        !matches!(self, Self::MappedCircuit)
    }

    pub fn is_substation_bus(self) -> bool {
        matches!(self, Self::SyntheticBusFine | Self::SyntheticBusCoarse)
    }

    /// Confidence tier for weighted min-cut seam detection.
    pub fn min_cut_weight(self, has_anomalies: bool) -> u32 {
        match self {
            Self::SyntheticBusCoarse => 1,
            Self::SyntheticCircuit if has_anomalies => 2,
            Self::SyntheticCircuit => 5,
            Self::MappedCircuit | Self::SyntheticBusFine => 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BarrierKind {
    Switch,
    JumperNo,
    Converter,
    OpaqueConverterYard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenReason {
    TaggedOpen,
    TaggedSwitchable,
    InteriorSwitch,
    InteriorJumperNo,
    InteriorConverter,
    FrequencyConflict,
}

impl OpenReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaggedOpen => "tagged_open",
            Self::TaggedSwitchable => "tagged_switchable",
            Self::InteriorSwitch => "interior_switch",
            Self::InteriorJumperNo => "interior_jumper_no",
            Self::InteriorConverter => "interior_converter",
            Self::FrequencyConflict => "frequency_conflict",
        }
    }

    pub fn from_barrier(kind: BarrierKind) -> Self {
        match kind {
            BarrierKind::Switch => Self::InteriorSwitch,
            BarrierKind::JumperNo => Self::InteriorJumperNo,
            BarrierKind::Converter | BarrierKind::OpaqueConverterYard => Self::InteriorConverter,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubstationModeReason {
    InternalWiring,
    InternalWiringWithBarriers,
    NoInternalWiring,
}

impl SubstationModeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InternalWiring => "internal_wiring",
            Self::InternalWiringWithBarriers => "internal_wiring_with_barriers",
            Self::NoInternalWiring => "no_internal_wiring",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CircuitLinkKind {
    SharedNode,
    SubstationEndpoint,
    UnmarkedCrossing,
    VoltageMismatch,
}

impl CircuitLinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SharedNode => "shared_node",
            Self::SubstationEndpoint => "substation_endpoint",
            Self::UnmarkedCrossing => "unmarked_crossing",
            Self::VoltageMismatch => "voltage_mismatch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubstationMode {
    /// Coarse substation polygon with no mapped internal wiring or barriers.
    Coarse,
    /// Finely mapped substation with mapped internal wiring and/or barriers.
    Fine { has_barriers: bool },
    /// Non-bridging substation (`transition`, `opaque_converter`, `traction`).
    NonBridging,
}

#[derive(Debug, Clone)]
pub struct LineInput {
    pub osm_id: i64,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub freq: LineFreq,
    pub frequency_raw: Option<String>,
    pub is_dc: bool,
    pub line_subtype: Option<String>,
    pub operator: Option<String>,
    pub length_km: f64,
    pub lat: f64,
    pub lon: f64,
    pub bbox: [f64; 4],
    pub nodes: Vec<i64>,
    /// Set when this way is an internal way (busbar/bay or covered >=40 kV way)
    /// belonging to a finely mapped substation.
    pub in_substation: Option<(char, i64)>,
}

#[derive(Debug, Clone)]
pub struct SubstationInput {
    pub osm_type: char,
    pub osm_id: i64,
    pub name: Option<String>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub bbox: [f64; 4],
    pub mode: SubstationMode,
    /// `(way_osm_id, is_start)` for bulk AC line endpoints touching this substation
    /// (`None` matches all runs of a way in unit tests).
    pub way_ends: Vec<(i64, Option<bool>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappedRelationKind {
    Circuit,
    Route,
}

#[derive(Debug, Clone)]
pub struct MappedCircuitInput {
    pub osm_id: i64,
    pub rel_kind: MappedRelationKind,
    pub normally_open: bool,
    pub open_reason: Option<OpenReason>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub freq: LineFreq,
    pub frequency_raw: Option<String>,
    pub is_dc: bool,
    /// Expanded member way IDs (including 1 level of nested child circuit relations,
    /// excluding substation/plant/equipment roles).
    pub way_ids: Vec<i64>,
    /// Explicit substation members (`role IN ('substation', 'sub_station', 'endpoint')`).
    pub substation_refs: Vec<(char, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnomalyKind {
    UnmarkedCrossing,
    VoltageMismatch,
    OperatorMismatch,
}

impl AnomalyKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnmarkedCrossing => "unmarked_crossing",
            Self::VoltageMismatch => "voltage_mismatch",
            Self::OperatorMismatch => "operator_mismatch",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitAnomaly {
    pub node_id: i64,
    pub kind: AnomalyKind,
    pub incident_ways: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolvedCircuitMember {
    pub circuit_id: i64,
    /// `'L'` for a way (or split way part), `'S'` for a substation polygon.
    pub member_kind: char,
    pub osm_type: char,
    pub osm_id: i64,
    /// `-1` for a whole way or substation; `>= 0` for a split way part.
    pub part_idx: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolvedCircuitEdge {
    pub circuit_a: i64,
    pub circuit_b: i64,
    pub link_kind: CircuitLinkKind,
    pub via_osm_type: Option<char>,
    pub via_osm_id: i64,
    pub weight: u32,
}

#[derive(Debug, Clone)]
pub struct SolvedCircuit {
    pub circuit_id: i64,
    pub kind: SolvedCircuitKind,
    pub mode_reason: Option<SubstationModeReason>,
    pub normally_open: bool,
    pub open_reason: Option<OpenReason>,
    pub substation_osm_type: Option<char>,
    pub substation_osm_id: Option<i64>,
    pub bus_index: Option<i32>,
    pub bus_count: Option<i32>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub freq: LineFreq,
    pub frequency_raw: Option<String>,
    pub is_dc: bool,
    pub length_km: f64,
    pub lat: f64,
    pub lon: f64,
    pub bbox: [f64; 4],
    pub substation_names: Vec<String>,
    /// Canonical anchor way OSM ID (for unnamed `#<osm_id>` grid labels).
    pub anchor_osm_id: i64,
    pub anchor_is_split: bool,
    /// Distinct way OSM IDs owned by this circuit (used for grid stats & projection).
    pub way_ids: Vec<i64>,
    /// Way-run indices (`(line_idx, run_idx)`) belonging to this circuit (populated for
    /// synthetic circuits & fine substation buses to enable local anomaly pinpointing).
    pub way_runs: Vec<(usize, usize)>,
    pub anomalies: Vec<CircuitAnomaly>,
}

impl SolvedCircuit {
    /// Whether this circuit participates in Stage 2 synchronous AC grid Union-Find.
    pub fn is_active_ac(&self) -> bool {
        if self.normally_open || self.is_dc {
            return false;
        }
        if matches!(self.freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed) {
            return false;
        }
        match self.kind {
            SolvedCircuitKind::MappedCircuit | SolvedCircuitKind::SyntheticCircuit => {
                self.max_voltage.is_none_or(|v| v >= CORE_MIN_VOLTAGE)
            }
            SolvedCircuitKind::SyntheticBusFine | SolvedCircuitKind::SyntheticBusCoarse => true,
        }
    }
}

/// One unblocked contiguous vertex slice `[start..end)` along a `LineInput`.
#[derive(Debug, Clone)]
pub struct WayRun {
    pub line_idx: usize,
    pub run_idx: usize,
    pub start: usize,
    pub end: usize,
    pub is_start: bool,
    pub is_end: bool,
    pub circuit_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct CircuitSolveOutput {
    pub circuits: Vec<SolvedCircuit>,
    pub members: Vec<SolvedCircuitMember>,
    pub edges: Vec<SolvedCircuitEdge>,
    /// Per-line unblocked runs for unmapped ways split by interior barriers.
    pub line_runs: Vec<(usize, usize)>,
    pub line_run_range: Vec<(usize, usize)>,
    /// For each unmapped run index `0..run_circuits.len()`, the `circuit_id` that owns it.
    pub run_circuits: Vec<Option<i64>>,
    /// For each line index, the `circuit_id`s covering it when unsplit (mapped or synthetic).
    pub line_circuits: Vec<Vec<i64>>,
    /// For each substation `(osm_type, osm_id)`, the active circuit IDs touching it.
    pub substation_incident_circuits: HashMap<(char, i64), Vec<i64>>,
    pub freq_blocked_nodes: usize,
    pub freq_blocked_subs: usize,
    pub multi_circuit_ways: usize,
    pub open_circuit_ways: usize,
    pub circuit_partitioned_nodes: usize,
}

/// Produce a deterministic negative 53-bit-safe `i64` in `[-(2^52 - 1), -1]`
/// so synthetic IDs never collide with positive OSM relation IDs and survive
/// JS `JSON.parse` without `Number.MAX_SAFE_INTEGER` precision loss.
pub fn synthetic_circuit_id(tag: u8, osm_type: char, osm_id: i64, part_idx: i64) -> i64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for b in [tag, osm_type as u8] {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    for b in osm_id.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    for b in part_idx.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    let masked = ((h ^ (h >> 52)) & ((1_u64 << 52) - 1)).max(1);
    -(masked as i64)
}

fn alloc_synthetic_id(
    used: &mut HashSet<i64>,
    tag: u8,
    osm_type: char,
    osm_id: i64,
    part_idx: i64,
) -> i64 {
    let mut id = synthetic_circuit_id(tag, osm_type, osm_id, part_idx);
    while !used.insert(id) {
        id -= 1;
        if id <= -((1_i64 << 52) - 1) {
            id = -1;
        }
    }
    id
}

pub fn format_voltage_pretty(volts: i32) -> String {
    if volts >= 1_000 {
        let kv = f64::from(volts) / 1_000.0;
        let formatted = format!("{kv:.1}");
        let trimmed = formatted.strip_suffix(".0").unwrap_or(&formatted);
        format!("{trimmed} kV")
    } else {
        format!("{volts} V")
    }
}

fn merge_bbox(acc: &mut Option<[f64; 4]>, b: [f64; 4]) {
    if b == [0.0, 0.0, 0.0, 0.0] {
        return;
    }
    match acc {
        None => *acc = Some(b),
        Some(a) => {
            a[0] = a[0].min(b[0]);
            a[1] = a[1].min(b[1]);
            a[2] = a[2].max(b[2]);
            a[3] = a[3].max(b[3]);
        }
    }
}

fn merge_freq(freqs: impl IntoIterator<Item = LineFreq>) -> (LineFreq, bool) {
    let mut seen_50 = false;
    let mut seen_60 = false;
    let mut seen_mixed = false;
    for f in freqs {
        match f {
            LineFreq::Hz50 => seen_50 = true,
            LineFreq::Hz60 => seen_60 = true,
            LineFreq::Mixed => seen_mixed = true,
            _ => {}
        }
    }
    if seen_mixed || (seen_50 && seen_60) {
        (LineFreq::Mixed, true)
    } else if seen_50 {
        (LineFreq::Hz50, false)
    } else if seen_60 {
        (LineFreq::Hz60, false)
    } else {
        (LineFreq::Unknown, false)
    }
}

fn has_freq_conflict_iter(freqs: impl IntoIterator<Item = LineFreq>) -> bool {
    merge_freq(freqs).1
}

/// Check whether a mapped AC circuit has an interior electrical barrier that cuts
/// across the circuit (making the whole mapped circuit `normally_open`), vs. only
/// endpoint barriers at outer terminals of a connected circuit.
fn detect_mapped_circuit_interior_barrier(
    member_line_indices: &[usize],
    lines: &[LineInput],
    blocked_nodes: &HashMap<i64, BarrierKind>,
) -> Option<BarrierKind> {
    if member_line_indices.is_empty() || blocked_nodes.is_empty() {
        return None;
    }

    // 1. Any blocked node at a strictly interior vertex of a member way cuts the way.
    // 2. Any blocked node appearing on >= 2 distinct member ways cuts between those ways.
    let mut blocked_way_count: HashMap<i64, (usize, BarrierKind)> = HashMap::new();
    let mut any_blocked: Option<BarrierKind> = None;

    for &line_idx in member_line_indices {
        let nodes = &lines[line_idx].nodes;
        let len = nodes.len();
        let mut seen_in_way: HashSet<i64> = HashSet::new();
        for (pos, &nid) in nodes.iter().enumerate() {
            if let Some(&bkind) = blocked_nodes.get(&nid) {
                if any_blocked.is_none() {
                    any_blocked = Some(bkind);
                }
                if pos > 0 && pos + 1 < len {
                    return Some(bkind);
                }
                if seen_in_way.insert(nid) {
                    let entry = blocked_way_count.entry(nid).or_insert((0, bkind));
                    entry.0 += 1;
                    if entry.0 >= 2 {
                        return Some(entry.1);
                    }
                }
            }
        }
    }

    // 3. If the circuit has >= 2 ways that are NOT connected to each other via
    //    unblocked nodes AND any member way terminates at a blocked node, the
    //    circuit spans a barrier gap and must be treated as open.
    if member_line_indices.len() >= 2
        && let Some(bkind) = any_blocked
    {
        let mut dsu = Dsu::new(member_line_indices.len());
        let mut node_owner: HashMap<i64, usize> = HashMap::new();
        for (local_i, &line_idx) in member_line_indices.iter().enumerate() {
            for &nid in &lines[line_idx].nodes {
                if blocked_nodes.contains_key(&nid) {
                    continue;
                }
                if let Some(&prev) = node_owner.get(&nid) {
                    dsu.union(prev, local_i);
                } else {
                    node_owner.insert(nid, local_i);
                }
            }
        }
        let first_root = dsu.find(0);
        if (1..member_line_indices.len()).any(|i| dsu.find(i) != first_root) {
            return Some(bkind);
        }
    }

    None
}

/// Core pure-Rust Stage 1 electrical connectivity solver.
///
/// Takes raw OSM lines, substations, barriers, crossings, and mapped circuit
/// relations, and produces atomic `SolvedCircuit`s (mapped circuits, synthetic
/// inter-substation circuits, fine substation buses, coarse substation buses)
/// connected by weighted `SolvedCircuitEdge`s.
pub fn solve_circuits(
    lines: &[LineInput],
    blocked_nodes: &HashMap<i64, BarrierKind>,
    crossing_nodes: &HashSet<i64>,
    substations: &[SubstationInput],
    mapped_circuits: &[MappedCircuitInput],
) -> CircuitSolveOutput {
    let n = lines.len();
    let mut way_to_idx: HashMap<i64, usize> = HashMap::with_capacity(n);
    for (idx, l) in lines.iter().enumerate() {
        way_to_idx.insert(l.osm_id, idx);
    }

    let mut sub_by_key: HashMap<(char, i64), usize> = HashMap::with_capacity(substations.len());
    for (idx, s) in substations.iter().enumerate() {
        sub_by_key.insert((s.osm_type, s.osm_id), idx);
    }

    let mut used_ids: HashSet<i64> = HashSet::with_capacity(mapped_circuits.len() + n);
    let mut circuits: Vec<SolvedCircuit> = Vec::new();
    let mut circuit_id_to_idx: HashMap<i64, usize> = HashMap::new();
    let mut members: Vec<SolvedCircuitMember> = Vec::new();

    // Track per-line bulk AC mapped circuit coverage (both closed and open).
    let mut line_active_mapped: Vec<Vec<i64>> = vec![Vec::new(); n];
    let mut line_has_open_mapped: Vec<bool> = vec![false; n];
    let mut line_all_mapped_circuits: Vec<Vec<i64>> = vec![Vec::new(); n];

    // -----------------------------------------------------------------------
    // 1. Mapped circuits (`mapped_circuit`)
    // -----------------------------------------------------------------------
    let mut mapped_sorted: Vec<&MappedCircuitInput> = mapped_circuits.iter().collect();
    mapped_sorted.sort_unstable_by_key(|c| c.osm_id);

    for mc in mapped_sorted {
        if !used_ids.insert(mc.osm_id) {
            continue;
        }
        let mut member_line_indices: Vec<usize> = mc
            .way_ids
            .iter()
            .filter_map(|wid| way_to_idx.get(wid).copied())
            .collect();
        member_line_indices.sort_unstable();
        member_line_indices.dedup();

        // Check whether this mapped circuit participates in bulk AC (>=40 kV) topology.
        let is_non_ac = mc.is_dc
            || matches!(mc.freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed);
        let is_sub_40kv = mc.max_voltage.is_some_and(|v| v < CORE_MIN_VOLTAGE);
        let eligible_bulk_ac = !is_non_ac && !is_sub_40kv && !member_line_indices.is_empty();

        // Determine effective frequency & check for internal frequency conflict across ways.
        let (way_freq, way_freq_conflict) = merge_freq(
            member_line_indices
                .iter()
                .map(|&li| lines[li].freq)
                .chain(std::iter::once(mc.freq)),
        );
        let eff_freq = if mc.freq != LineFreq::Unknown {
            mc.freq
        } else {
            way_freq
        };

        let mut normally_open = mc.normally_open;
        let mut open_reason = mc.open_reason.or(if mc.normally_open {
            Some(OpenReason::TaggedOpen)
        } else {
            None
        });

        if eligible_bulk_ac && !normally_open {
            if way_freq_conflict {
                normally_open = true;
                open_reason = Some(OpenReason::FrequencyConflict);
            } else if let Some(bkind) =
                detect_mapped_circuit_interior_barrier(&member_line_indices, lines, blocked_nodes)
            {
                normally_open = true;
                open_reason = Some(OpenReason::from_barrier(bkind));
            }
        }

        // Compute aggregate metadata (voltage, length, centroid, bbox, substation names).
        let mut length_km = 0.0;
        let mut max_voltage = mc.max_voltage;
        let mut bbox: Option<[f64; 4]> = None;
        let mut lat_sum = 0.0;
        let mut lon_sum = 0.0;
        let mut coord_count = 0usize;
        let mut anchor_osm_id = i64::MAX;
        let mut way_ids_present: Vec<i64> = Vec::with_capacity(member_line_indices.len());

        for &li in &member_line_indices {
            let l = &lines[li];
            length_km += l.length_km;
            if max_voltage.is_none() || l.max_voltage > max_voltage {
                max_voltage = max_voltage.or(l.max_voltage);
            }
            merge_bbox(&mut bbox, l.bbox);
            lat_sum += l.lat;
            lon_sum += l.lon;
            coord_count += 1;
            anchor_osm_id = anchor_osm_id.min(l.osm_id);
            way_ids_present.push(l.osm_id);
        }

        let mut sub_names: Vec<String> = Vec::new();
        for &(stype, sid) in &mc.substation_refs {
            if let Some(&sidx) = sub_by_key.get(&(stype, sid)) {
                let s = &substations[sidx];
                merge_bbox(&mut bbox, s.bbox);
                if coord_count == 0 {
                    lat_sum += s.lat;
                    lon_sum += s.lon;
                    coord_count += 1;
                }
                if let Some(ref name) = s.name
                    && !name.is_empty()
                    && !sub_names.contains(name)
                {
                    sub_names.push(name.clone());
                }
            }
        }
        sub_names.sort();

        if way_ids_present.is_empty() && mc.substation_refs.is_empty() {
            continue;
        }
        if anchor_osm_id == i64::MAX {
            anchor_osm_id = mc.osm_id;
        }

        let (lat, lon) = if coord_count > 0 {
            (lat_sum / coord_count as f64, lon_sum / coord_count as f64)
        } else {
            (0.0, 0.0)
        };
        let voltage_pretty = mc
            .voltage_pretty
            .clone()
            .or_else(|| max_voltage.map(format_voltage_pretty));

        let cidx = circuits.len();
        circuits.push(SolvedCircuit {
            circuit_id: mc.osm_id,
            kind: SolvedCircuitKind::MappedCircuit,
            mode_reason: None,
            normally_open,
            open_reason,
            substation_osm_type: None,
            substation_osm_id: None,
            bus_index: None,
            bus_count: None,
            max_voltage,
            voltage_pretty,
            freq: eff_freq,
            frequency_raw: mc.frequency_raw.clone(),
            is_dc: mc.is_dc || eff_freq == LineFreq::Dc,
            length_km: (length_km * 10.0).round() / 10.0,
            lat,
            lon,
            bbox: bbox.unwrap_or([lon, lat, lon, lat]),
            substation_names: sub_names,
            anchor_osm_id,
            anchor_is_split: false,
            way_ids: way_ids_present,
            way_runs: Vec::new(),
            anomalies: Vec::new(),
        });
        circuit_id_to_idx.insert(mc.osm_id, cidx);

        for &li in &member_line_indices {
            line_all_mapped_circuits[li].push(mc.osm_id);
            members.push(SolvedCircuitMember {
                circuit_id: mc.osm_id,
                member_kind: 'L',
                osm_type: 'W',
                osm_id: lines[li].osm_id,
                part_idx: -1,
            });
            if eligible_bulk_ac {
                if normally_open {
                    line_has_open_mapped[li] = true;
                } else {
                    line_active_mapped[li].push(mc.osm_id);
                }
            }
        }
        for &(stype, sid) in &mc.substation_refs {
            members.push(SolvedCircuitMember {
                circuit_id: mc.osm_id,
                member_kind: 'S',
                osm_type: stype,
                osm_id: sid,
                part_idx: -1,
            });
        }
    }

    // Track multi-circuit ways, open-circuit ways, and interior nodes of multi-circuit ways.
    let mut multi_circuit_ways = 0usize;
    let mut open_circuit_ways = 0usize;
    let mut line_is_multi_mapped = vec![false; n];
    let mut multi_interior_nodes: HashSet<i64> = HashSet::new();
    let mut multi_any_nodes: HashSet<i64> = HashSet::new();

    for idx in 0..n {
        if line_active_mapped[idx].len() >= 2 {
            line_is_multi_mapped[idx] = true;
            multi_circuit_ways += 1;
            let nodes = &lines[idx].nodes;
            for (pos, &nid) in nodes.iter().enumerate() {
                if !blocked_nodes.contains_key(&nid) && !crossing_nodes.contains(&nid) {
                    multi_any_nodes.insert(nid);
                    if pos > 0 && pos + 1 < nodes.len() {
                        multi_interior_nodes.insert(nid);
                    }
                }
            }
        } else if line_active_mapped[idx].is_empty() && line_has_open_mapped[idx] {
            open_circuit_ways += 1;
        }
    }

    // -----------------------------------------------------------------------
    // 2. Split unmapped AC ways at interior blocked nodes into runs
    // -----------------------------------------------------------------------
    let mut runs: Vec<WayRun> = Vec::new();
    let mut line_runs: Vec<(usize, usize)> = Vec::new();
    let mut line_run_range: Vec<(usize, usize)> = vec![(0, 0); n];

    for (idx, l) in lines.iter().enumerate() {
        // Ways already covered by active or open bulk AC mapped circuits do not spawn
        // synthetic circuits.
        if !line_active_mapped[idx].is_empty() || line_has_open_mapped[idx] {
            continue;
        }
        // Skip non-AC ways and external <40 kV ways (internal fine-substation busbars/bays
        // with unknown or any voltage ARE included in fine substation bus synthesis).
        if l.is_dc || matches!(l.freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed) {
            continue;
        }
        if l.in_substation.is_none() && l.max_voltage.is_none_or(|v| v < CORE_MIN_VOLTAGE) {
            continue;
        }

        let run_range_start = line_runs.len();
        let mut raw_runs: Vec<(usize, usize, bool, bool)> = Vec::new();
        if l.nodes.is_empty() {
            raw_runs.push((0, 0, true, true));
        } else {
            let mut run_start: Option<usize> = None;
            for (pos, &nid) in l.nodes.iter().enumerate() {
                if blocked_nodes.contains_key(&nid) {
                    if let Some(start) = run_start.take() {
                        raw_runs.push((start, pos, start == 0, false));
                    }
                } else if run_start.is_none() {
                    run_start = Some(pos);
                }
            }
            if let Some(start) = run_start {
                raw_runs.push((start, l.nodes.len(), start == 0, true));
            }
        }

        for (local_run_idx, (start, end, is_start, is_end)) in raw_runs.into_iter().enumerate() {
            line_runs.push((start, end));
            runs.push(WayRun {
                line_idx: idx,
                run_idx: local_run_idx,
                start,
                end,
                is_start,
                is_end,
                circuit_id: None,
            });
        }
        line_run_range[idx] = (run_range_start, line_runs.len());
    }

    // Index substation terminal nodes so synthetic inter-substation circuits stop at
    // substation boundaries instead of merging across a substation polygon.
    let mut sub_terminal_nodes: HashSet<i64> = HashSet::new();
    let mut way_end_subs: HashMap<(usize, bool), Vec<usize>> = HashMap::new();
    for (sidx, sub) in substations.iter().enumerate() {
        for &(wid, is_start) in &sub.way_ends {
            let Some(&line_idx) = way_to_idx.get(&wid) else {
                continue;
            };
            let nodes = &lines[line_idx].nodes;
            match is_start {
                Some(true) => {
                    way_end_subs.entry((line_idx, true)).or_default().push(sidx);
                    if let Some(&first) = nodes.first() {
                        sub_terminal_nodes.insert(first);
                    }
                }
                Some(false) => {
                    way_end_subs
                        .entry((line_idx, false))
                        .or_default()
                        .push(sidx);
                    if let Some(&last) = nodes.last() {
                        sub_terminal_nodes.insert(last);
                    }
                }
                None => {
                    way_end_subs.entry((line_idx, true)).or_default().push(sidx);
                    way_end_subs
                        .entry((line_idx, false))
                        .or_default()
                        .push(sidx);
                    if let Some(&first) = nodes.first() {
                        sub_terminal_nodes.insert(first);
                    }
                    if let Some(&last) = nodes.last() {
                        sub_terminal_nodes.insert(last);
                    }
                }
            }
        }
    }

    let mut freq_blocked_nodes = 0usize;
    let mut freq_blocked_subs = 0usize;

    // -----------------------------------------------------------------------
    // 3. Synthesize fine substation buses (`synthetic_bus_fine`)
    // -----------------------------------------------------------------------
    let mut fine_sub_runs: HashMap<(char, i64), Vec<usize>> = HashMap::new();
    let mut fine_sub_internal_nodes: HashSet<i64> = HashSet::new();
    for (run_global_idx, r) in runs.iter().enumerate() {
        if let Some(sub_key) = lines[r.line_idx].in_substation {
            fine_sub_runs.entry(sub_key).or_default().push(run_global_idx);
            for &nid in &lines[r.line_idx].nodes[r.start..r.end] {
                if !crossing_nodes.contains(&nid) {
                    fine_sub_internal_nodes.insert(nid);
                }
            }
        }
    }

    for sub in substations {
        let SubstationMode::Fine { has_barriers } = sub.mode else {
            continue;
        };
        let sub_key = (sub.osm_type, sub.osm_id);
        let Some(sub_run_indices) = fine_sub_runs.get(&sub_key) else {
            continue;
        };
        if sub_run_indices.is_empty() {
            continue;
        }

        // Union internal runs sharing unblocked non-crossing nodes (respecting frequency).
        let mut dsu = Dsu::new(sub_run_indices.len());
        let mut node_to_local: HashMap<i64, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in sub_run_indices.iter().enumerate() {
            let r = &runs[ridx];
            for &nid in &lines[r.line_idx].nodes[r.start..r.end] {
                if !crossing_nodes.contains(&nid) {
                    node_to_local.entry(nid).or_default().push(local_i);
                }
            }
        }
        for mut inc in node_to_local.into_values() {
            inc.sort_unstable();
            inc.dedup();
            if inc.len() < 2 {
                continue;
            }
            if has_freq_conflict_iter(inc.iter().map(|&li| lines[runs[sub_run_indices[li]].line_idx].freq))
            {
                freq_blocked_nodes += 1;
                continue;
            }
            let first = inc[0];
            for &other in &inc[1..] {
                dsu.union(first, other);
            }
        }

        let mut islands: HashMap<usize, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in sub_run_indices.iter().enumerate() {
            islands.entry(dsu.find(local_i)).or_default().push(ridx);
        }

        // Sort islands deterministically for stable bus_index (1..=bus_count).
        let mut island_list: Vec<(Option<i32>, i64, usize, Vec<usize>)> = islands
            .into_values()
            .map(|mut rlist| {
                rlist.sort_unstable_by_key(|&ri| (lines[runs[ri].line_idx].osm_id, runs[ri].run_idx));
                let max_v = rlist
                    .iter()
                    .filter_map(|&ri| lines[runs[ri].line_idx].max_voltage)
                    .max();
                let anchor_way = lines[runs[rlist[0]].line_idx].osm_id;
                let anchor_run = runs[rlist[0]].run_idx;
                (max_v, anchor_way, anchor_run, rlist)
            })
            .collect();
        island_list.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        let bus_count = i32::try_from(island_list.len()).unwrap_or(i32::MAX);
        let mode_reason = if has_barriers {
            SubstationModeReason::InternalWiringWithBarriers
        } else {
            SubstationModeReason::InternalWiring
        };

        for (bus_pos, (island_max_v, anchor_way, anchor_run, rlist)) in
            island_list.into_iter().enumerate()
        {
            let cid = alloc_synthetic_id(
                &mut used_ids,
                2,
                sub.osm_type,
                sub.osm_id ^ anchor_way.rotate_left(13),
                anchor_run as i64,
            );

            let mut length_km = 0.0;
            let mut bbox: Option<[f64; 4]> = Some(sub.bbox);
            let mut way_ids_set: Vec<i64> = Vec::new();
            let mut way_runs_list: Vec<(usize, usize)> = Vec::with_capacity(rlist.len());
            let mut freqs: Vec<LineFreq> = Vec::with_capacity(rlist.len());
            let mut freq_raw: Option<String> = None;

            for &ridx in &rlist {
                runs[ridx].circuit_id = Some(cid);
                let li = runs[ridx].line_idx;
                let l = &lines[li];
                let total_runs = line_run_range[li].1 - line_run_range[li].0;
                length_km += l.length_km / total_runs.max(1) as f64;
                merge_bbox(&mut bbox, l.bbox);
                way_ids_set.push(l.osm_id);
                way_runs_list.push((li, runs[ridx].run_idx));
                freqs.push(l.freq);
                if freq_raw.is_none() {
                    freq_raw = l.frequency_raw.clone();
                }
            }
            way_ids_set.sort_unstable();
            way_ids_set.dedup();

            let (eff_freq, _) = merge_freq(freqs);
            let max_voltage = island_max_v.or(sub.max_voltage);
            let voltage_pretty = max_voltage
                .map(format_voltage_pretty)
                .or_else(|| sub.voltage_pretty.clone());
            let anchor_is_split = (line_run_range[runs[rlist[0]].line_idx].1
                - line_run_range[runs[rlist[0]].line_idx].0)
                > 1;

            let cidx = circuits.len();
            circuits.push(SolvedCircuit {
                circuit_id: cid,
                kind: SolvedCircuitKind::SyntheticBusFine,
                mode_reason: Some(mode_reason),
                normally_open: false,
                open_reason: None,
                substation_osm_type: Some(sub.osm_type),
                substation_osm_id: Some(sub.osm_id),
                bus_index: Some((bus_pos + 1) as i32),
                bus_count: Some(bus_count),
                max_voltage,
                voltage_pretty,
                freq: eff_freq,
                frequency_raw: freq_raw,
                is_dc: false,
                length_km: (length_km * 10.0).round() / 10.0,
                lat: sub.lat,
                lon: sub.lon,
                bbox: bbox.unwrap_or(sub.bbox),
                substation_names: sub.name.clone().into_iter().collect(),
                anchor_osm_id: anchor_way,
                anchor_is_split,
                way_ids: way_ids_set,
                way_runs: way_runs_list,
                anomalies: Vec::new(),
            });
            circuit_id_to_idx.insert(cid, cidx);

            members.push(SolvedCircuitMember {
                circuit_id: cid,
                member_kind: 'S',
                osm_type: sub.osm_type,
                osm_id: sub.osm_id,
                part_idx: -1,
            });
        }
    }

    // -----------------------------------------------------------------------
    // 4. Synthesize inter-substation circuits (`synthetic_circuit`, Option A)
    // -----------------------------------------------------------------------
    let ext_run_indices: Vec<usize> = (0..runs.len())
        .filter(|&ri| runs[ri].circuit_id.is_none() && lines[runs[ri].line_idx].in_substation.is_none())
        .collect();

    if !ext_run_indices.is_empty() {
        let mut ext_dsu = Dsu::new(ext_run_indices.len());
        let mut ext_node_to_local: HashMap<i64, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in ext_run_indices.iter().enumerate() {
            let r = &runs[ridx];
            for &nid in &lines[r.line_idx].nodes[r.start..r.end] {
                if !crossing_nodes.contains(&nid) {
                    ext_node_to_local.entry(nid).or_default().push(local_i);
                }
            }
        }

        // Also record nodes touched by any active mapped circuit so synthetic circuits
        // stop cleanly at mapped-circuit handoff nodes (still connected via Stage 1 edges!).
        let mut mapped_circuit_nodes: HashSet<i64> = HashSet::new();
        for (li, cids) in line_active_mapped.iter().enumerate() {
            if !cids.is_empty() {
                for &nid in &lines[li].nodes {
                    if !blocked_nodes.contains_key(&nid) && !crossing_nodes.contains(&nid) {
                        mapped_circuit_nodes.insert(nid);
                    }
                }
            }
        }

        let mut node_anomalies: Vec<(usize, CircuitAnomaly)> = Vec::new();
        for (nid, mut inc) in ext_node_to_local {
            inc.sort_unstable();
            inc.dedup();
            if inc.len() < 2 {
                continue;
            }
            // Stop synthetic_circuit merging at substation boundaries, fine substation
            // internal wiring, multi-circuit towers, or mapped-circuit junctions.
            if sub_terminal_nodes.contains(&nid)
                || fine_sub_internal_nodes.contains(&nid)
                || multi_any_nodes.contains(&nid)
                || mapped_circuit_nodes.contains(&nid)
            {
                continue;
            }
            if has_freq_conflict_iter(
                inc.iter()
                    .map(|&li| lines[runs[ext_run_indices[li]].line_idx].freq),
            ) {
                freq_blocked_nodes += 1;
                continue;
            }

            // Detect internal anomalies on this merged node for weighted min-cut pinpointing.
            let mut inc_ways: Vec<i64> = inc
                .iter()
                .map(|&li| lines[runs[ext_run_indices[li]].line_idx].osm_id)
                .collect();
            inc_ways.sort_unstable();
            inc_ways.dedup();

            // Compute topological degree at `nid` (interior vertex counts as degree 2).
            let mut degree = 0usize;
            for &local_i in &inc {
                let r = &runs[ext_run_indices[local_i]];
                let nodes = &lines[r.line_idx].nodes;
                for (pos, &node_val) in nodes[r.start..r.end].iter().enumerate() {
                    if node_val == nid {
                        let abs_pos = r.start + pos;
                        degree += if abs_pos == 0 || abs_pos + 1 == nodes.len() {
                            1
                        } else {
                            2
                        };
                    }
                }
            }

            let mut voltages: Vec<i32> = inc
                .iter()
                .filter_map(|&li| lines[runs[ext_run_indices[li]].line_idx].max_voltage)
                .collect();
            voltages.sort_unstable();
            voltages.dedup();

            let mut operators: Vec<&str> = inc
                .iter()
                .filter_map(|&li| {
                    lines[runs[ext_run_indices[li]].line_idx]
                        .operator
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .collect();
            operators.sort_unstable();
            operators.dedup();

            if degree >= 4 {
                node_anomalies.push((
                    inc[0],
                    CircuitAnomaly {
                        node_id: nid,
                        kind: AnomalyKind::UnmarkedCrossing,
                        incident_ways: inc_ways.clone(),
                    },
                ));
            } else if voltages.len() >= 2 {
                node_anomalies.push((
                    inc[0],
                    CircuitAnomaly {
                        node_id: nid,
                        kind: AnomalyKind::VoltageMismatch,
                        incident_ways: inc_ways.clone(),
                    },
                ));
            } else if operators.len() >= 2 {
                node_anomalies.push((
                    inc[0],
                    CircuitAnomaly {
                        node_id: nid,
                        kind: AnomalyKind::OperatorMismatch,
                        incident_ways: inc_ways.clone(),
                    },
                ));
            }

            let first = inc[0];
            for &other in &inc[1..] {
                ext_dsu.union(first, other);
            }
        }

        let mut anomalies_by_root: HashMap<usize, Vec<CircuitAnomaly>> = HashMap::new();
        for (local_i, anom) in node_anomalies {
            anomalies_by_root
                .entry(ext_dsu.find(local_i))
                .or_default()
                .push(anom);
        }

        let mut ext_comps: HashMap<usize, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in ext_run_indices.iter().enumerate() {
            ext_comps.entry(ext_dsu.find(local_i)).or_default().push(ridx);
        }

        let mut comp_list: Vec<(usize, Vec<usize>)> = ext_comps.into_iter().collect();
        for (_, rlist) in &mut comp_list {
            rlist.sort_unstable_by_key(|&ri| (lines[runs[ri].line_idx].osm_id, runs[ri].run_idx));
        }
        comp_list.sort_by_key(|(_, rlist)| {
            (lines[runs[rlist[0]].line_idx].osm_id, runs[rlist[0]].run_idx)
        });

        for (root, rlist) in comp_list {
            let anchor_line_idx = runs[rlist[0]].line_idx;
            let anchor_way = lines[anchor_line_idx].osm_id;
            let anchor_run = runs[rlist[0]].run_idx;
            let cid = alloc_synthetic_id(&mut used_ids, 1, 'W', anchor_way, anchor_run as i64);

            let mut length_km = 0.0;
            let mut max_voltage: Option<i32> = None;
            let mut bbox: Option<[f64; 4]> = None;
            let mut lat_sum = 0.0;
            let mut lon_sum = 0.0;
            let mut way_ids_set: Vec<i64> = Vec::with_capacity(rlist.len());
            let mut way_runs_list: Vec<(usize, usize)> = Vec::with_capacity(rlist.len());
            let mut freqs: Vec<LineFreq> = Vec::with_capacity(rlist.len());
            let mut freq_raw: Option<String> = None;
            let mut touched_sub_indices: Vec<usize> = Vec::new();

            for &ridx in &rlist {
                runs[ridx].circuit_id = Some(cid);
                let li = runs[ridx].line_idx;
                let l = &lines[li];
                let total_runs = line_run_range[li].1 - line_run_range[li].0;
                length_km += l.length_km / total_runs.max(1) as f64;
                max_voltage = match (max_voltage, l.max_voltage) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                merge_bbox(&mut bbox, l.bbox);
                lat_sum += l.lat;
                lon_sum += l.lon;
                way_ids_set.push(l.osm_id);
                way_runs_list.push((li, runs[ridx].run_idx));
                freqs.push(l.freq);
                if freq_raw.is_none() {
                    freq_raw = l.frequency_raw.clone();
                }

                if runs[ridx].is_start
                    && let Some(slist) = way_end_subs.get(&(li, true))
                {
                    touched_sub_indices.extend(slist.iter().copied());
                }
                if runs[ridx].is_end
                    && let Some(slist) = way_end_subs.get(&(li, false))
                {
                    touched_sub_indices.extend(slist.iter().copied());
                }
            }
            way_ids_set.sort_unstable();
            way_ids_set.dedup();
            touched_sub_indices.sort_unstable();
            touched_sub_indices.dedup();

            let mut sub_names: Vec<String> = Vec::new();
            for sidx in &touched_sub_indices {
                let s = &substations[*sidx];
                if let Some(ref name) = s.name
                    && !name.is_empty()
                    && !sub_names.contains(name)
                {
                    sub_names.push(name.clone());
                }
                members.push(SolvedCircuitMember {
                    circuit_id: cid,
                    member_kind: 'S',
                    osm_type: s.osm_type,
                    osm_id: s.osm_id,
                    part_idx: -1,
                });
            }
            sub_names.sort();

            let (eff_freq, _) = merge_freq(freqs);
            let lat = lat_sum / rlist.len() as f64;
            let lon = lon_sum / rlist.len() as f64;
            let anchor_is_split =
                (line_run_range[anchor_line_idx].1 - line_run_range[anchor_line_idx].0) > 1;
            let anomalies = anomalies_by_root.remove(&root).unwrap_or_default();

            let cidx = circuits.len();
            circuits.push(SolvedCircuit {
                circuit_id: cid,
                kind: SolvedCircuitKind::SyntheticCircuit,
                mode_reason: None,
                normally_open: false,
                open_reason: None,
                substation_osm_type: None,
                substation_osm_id: None,
                bus_index: None,
                bus_count: None,
                max_voltage,
                voltage_pretty: max_voltage.map(format_voltage_pretty),
                freq: eff_freq,
                frequency_raw: freq_raw,
                is_dc: false,
                length_km: (length_km * 10.0).round() / 10.0,
                lat,
                lon,
                bbox: bbox.unwrap_or([lon, lat, lon, lat]),
                substation_names: sub_names,
                anchor_osm_id: anchor_way,
                anchor_is_split,
                way_ids: way_ids_set,
                way_runs: way_runs_list,
                anomalies,
            });
            circuit_id_to_idx.insert(cid, cidx);
        }
    }

    // Populate whole-way `line_circuits` and `members` for unsplit synthetic ways.
    // (Split ways with >= 2 runs emit per-part members in Stage 2 after split coalescing.)
    let mut line_circuits: Vec<Vec<i64>> = vec![Vec::new(); n];
    for idx in 0..n {
        if !line_all_mapped_circuits[idx].is_empty() {
            line_circuits[idx] = line_all_mapped_circuits[idx].clone();
            continue;
        }
        let (rs, re) = line_run_range[idx];
        if rs == re {
            continue;
        }
        let mut cids: Vec<i64> = runs[rs..re].iter().filter_map(|r| r.circuit_id).collect();
        cids.sort_unstable();
        cids.dedup();
        if re - rs == 1 || cids.len() <= 1 {
            for &cid in &cids {
                members.push(SolvedCircuitMember {
                    circuit_id: cid,
                    member_kind: 'L',
                    osm_type: 'W',
                    osm_id: lines[idx].osm_id,
                    part_idx: -1,
                });
            }
            line_circuits[idx] = cids;
        }
    }

    // -----------------------------------------------------------------------
    // 5. Synthesize coarse substation buses (`synthetic_bus_coarse`) + edges
    // -----------------------------------------------------------------------
    let mut edges: Vec<SolvedCircuitEdge> = Vec::new();
    let mut seen_edges: HashSet<(i64, i64, CircuitLinkKind, i64)> = HashSet::new();
    let mut push_edge = |a: i64,
                         b: i64,
                         kind: CircuitLinkKind,
                         via_type: Option<char>,
                         via_id: i64,
                         weight: u32| {
        if a == b {
            return;
        }
        let (ca, cb) = if a < b { (a, b) } else { (b, a) };
        if seen_edges.insert((ca, cb, kind, via_id)) {
            edges.push(SolvedCircuitEdge {
                circuit_a: ca,
                circuit_b: cb,
                link_kind: kind,
                via_osm_type: via_type,
                via_osm_id: via_id,
                weight,
            });
        }
    };

    // Helper: collect active AC circuit IDs at a specific `(way_osm_id, is_start)`.
    let circuits_at_way_end = |line_idx: usize, is_start: Option<bool>| -> Vec<i64> {
        if !line_active_mapped[line_idx].is_empty() {
            return line_active_mapped[line_idx].clone();
        }
        if line_has_open_mapped[line_idx] {
            return Vec::new();
        }
        let (rs, re) = line_run_range[line_idx];
        let mut out = Vec::new();
        for r in &runs[rs..re] {
            let matches = match is_start {
                Some(true) => r.is_start,
                Some(false) => r.is_end,
                None => true,
            };
            if matches && let Some(cid) = r.circuit_id {
                out.push(cid);
            }
        }
        out
    };

    let mut substation_incident_circuits: HashMap<(char, i64), Vec<i64>> =
        HashMap::with_capacity(substations.len());
    // Track sets of circuits already bridged by a coarse substation bus so Step 6
    // does not emit a redundant higher-weight SharedNode bypass edge across the
    // exact same coarse substation terminal.
    let mut coarse_bus_members: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut coarse_sub_terminal_buses: HashMap<i64, Vec<i64>> = HashMap::new();

    for sub in substations {
        let mut incident_cids: Vec<i64> = Vec::new();
        for &(wid, is_start) in &sub.way_ends {
            let Some(&li) = way_to_idx.get(&wid) else {
                continue;
            };
            incident_cids.extend(circuits_at_way_end(li, is_start));
        }
        // Fine substations also include their own synthesized internal buses.
        if let SubstationMode::Fine { .. } = sub.mode
            && let Some(sub_runs) = fine_sub_runs.get(&(sub.osm_type, sub.osm_id))
        {
            for &ri in sub_runs {
                if let Some(cid) = runs[ri].circuit_id {
                    incident_cids.push(cid);
                }
            }
        }
        incident_cids.sort_unstable();
        incident_cids.dedup();
        if incident_cids.is_empty() {
            continue;
        }

        if sub.mode == SubstationMode::Coarse {
            if incident_cids.len() >= 2
                && has_freq_conflict_iter(
                    incident_cids
                        .iter()
                        .filter_map(|cid| circuit_id_to_idx.get(cid))
                        .map(|&ci| circuits[ci].freq),
                )
            {
                freq_blocked_subs += 1;
                continue;
            }

            let bus_cid = alloc_synthetic_id(&mut used_ids, 3, sub.osm_type, sub.osm_id, 0);
            let (eff_freq, _) = merge_freq(
                incident_cids
                    .iter()
                    .filter_map(|cid| circuit_id_to_idx.get(cid))
                    .map(|&ci| circuits[ci].freq),
            );
            let max_voltage = sub.max_voltage.or_else(|| {
                incident_cids
                    .iter()
                    .filter_map(|cid| circuit_id_to_idx.get(cid))
                    .filter_map(|&ci| circuits[ci].max_voltage)
                    .max()
            });
            let voltage_pretty = sub
                .voltage_pretty
                .clone()
                .or_else(|| max_voltage.map(format_voltage_pretty));

            let cidx = circuits.len();
            circuits.push(SolvedCircuit {
                circuit_id: bus_cid,
                kind: SolvedCircuitKind::SyntheticBusCoarse,
                mode_reason: Some(SubstationModeReason::NoInternalWiring),
                normally_open: false,
                open_reason: None,
                substation_osm_type: Some(sub.osm_type),
                substation_osm_id: Some(sub.osm_id),
                bus_index: Some(1),
                bus_count: Some(1),
                max_voltage,
                voltage_pretty,
                freq: eff_freq,
                frequency_raw: None,
                is_dc: false,
                length_km: 0.0,
                lat: sub.lat,
                lon: sub.lon,
                bbox: sub.bbox,
                substation_names: sub.name.clone().into_iter().collect(),
                anchor_osm_id: sub.osm_id,
                anchor_is_split: false,
                way_ids: Vec::new(),
                way_runs: Vec::new(),
                anomalies: Vec::new(),
            });
            circuit_id_to_idx.insert(bus_cid, cidx);

            members.push(SolvedCircuitMember {
                circuit_id: bus_cid,
                member_kind: 'S',
                osm_type: sub.osm_type,
                osm_id: sub.osm_id,
                part_idx: -1,
            });

            for &other_cid in &incident_cids {
                push_edge(
                    bus_cid,
                    other_cid,
                    CircuitLinkKind::SubstationEndpoint,
                    Some(sub.osm_type),
                    sub.osm_id,
                    1,
                );
            }
            coarse_bus_members.insert(bus_cid, incident_cids.iter().copied().collect());
            for &(wid, is_start) in &sub.way_ends {
                if let Some(&li) = way_to_idx.get(&wid) {
                    let nodes = &lines[li].nodes;
                    match is_start {
                        Some(true) => {
                            if let Some(&first) = nodes.first() {
                                coarse_sub_terminal_buses.entry(first).or_default().push(bus_cid);
                            }
                        }
                        Some(false) => {
                            if let Some(&last) = nodes.last() {
                                coarse_sub_terminal_buses.entry(last).or_default().push(bus_cid);
                            }
                        }
                        None => {
                            if let Some(&first) = nodes.first() {
                                coarse_sub_terminal_buses.entry(first).or_default().push(bus_cid);
                            }
                            if let Some(&last) = nodes.last() {
                                coarse_sub_terminal_buses.entry(last).or_default().push(bus_cid);
                            }
                        }
                    }
                }
            }
            incident_cids.push(bus_cid);
        }

        substation_incident_circuits.insert((sub.osm_type, sub.osm_id), incident_cids);
    }

    // -----------------------------------------------------------------------
    // 6. Emit shared-node edges between distinct active AC circuits
    // -----------------------------------------------------------------------
    // Map each unblocked non-crossing OSM node to `(circuit_id, line_idx, is_multi_mapped)`.
    let mut node_incidents: HashMap<i64, Vec<(i64, usize, bool)>> = HashMap::new();

    for (li, l) in lines.iter().enumerate() {
        if !line_active_mapped[li].is_empty() {
            let is_multi = line_is_multi_mapped[li];
            for &nid in &l.nodes {
                if blocked_nodes.contains_key(&nid) || crossing_nodes.contains(&nid) {
                    continue;
                }
                let entry = node_incidents.entry(nid).or_default();
                for &cid in &line_active_mapped[li] {
                    entry.push((cid, li, is_multi));
                }
            }
        } else {
            let (rs, re) = line_run_range[li];
            for r in &runs[rs..re] {
                let Some(cid) = r.circuit_id else {
                    continue;
                };
                for &nid in &l.nodes[r.start..r.end] {
                    if crossing_nodes.contains(&nid) {
                        continue;
                    }
                    node_incidents.entry(nid).or_default().push((cid, li, false));
                }
            }
        }
    }

    let mut circuit_partitioned_nodes = 0usize;
    let mut node_list: Vec<(i64, Vec<(i64, usize, bool)>)> = node_incidents.into_iter().collect();
    node_list.sort_unstable_by_key(|(nid, _)| *nid);

    for (nid, mut inc) in node_list {
        inc.sort_unstable();
        inc.dedup();

        // Collect distinct circuits at `nid`.
        let mut distinct_cids: Vec<i64> = inc.iter().map(|&(cid, _, _)| cid).collect();
        distinct_cids.sort_unstable();
        distinct_cids.dedup();
        if distinct_cids.len() < 2 {
            continue;
        }

        let has_multi = inc.iter().any(|&(_, _, m)| m);
        if has_multi {
            let first_line = inc[0].1;
            let has_multiple_ways = inc[1..].iter().any(|&(_, li, _)| li != first_line);

            // Check if any mapped circuit routes across `nid` onto >= 2 distinct ways.
            let mut cid_ways: HashMap<i64, Vec<usize>> = HashMap::new();
            for &(cid, li, _) in &inc {
                let entry = cid_ways.entry(cid).or_default();
                if !entry.contains(&li) {
                    entry.push(li);
                }
            }
            let circuit_routes_here = has_multiple_ways
                && cid_ways
                    .iter()
                    .any(|(&cid, ways)| cid > 0 && ways.len() >= 2);
            let multi_passes_through = multi_interior_nodes.contains(&nid);

            if !has_multiple_ways || circuit_routes_here || multi_passes_through {
                if circuit_routes_here || (has_multiple_ways && multi_passes_through) {
                    circuit_partitioned_nodes += 1;
                }
                // Do not short distinct circuits together at a partitioned multi-circuit node.
                continue;
            }
        }

        // If this node is a terminal of a coarse substation whose bus already bridges
        // all of these incident circuits, let connectivity flow through that coarse
        // bus (weight 1) instead of emitting a higher-weight SharedNode bypass edge.
        if let Some(bus_ids) = coarse_sub_terminal_buses.get(&nid)
            && bus_ids.iter().any(|bid| {
                coarse_bus_members
                    .get(bid)
                    .is_some_and(|set| distinct_cids.iter().all(|cid| set.contains(cid)))
            })
        {
            continue;
        }

        // Check frequency conflict across incident circuits.
        if has_freq_conflict_iter(
            distinct_cids
                .iter()
                .filter_map(|cid| circuit_id_to_idx.get(cid))
                .map(|&ci| circuits[ci].freq),
        ) {
            freq_blocked_nodes += 1;
            continue;
        }

        // Classify edge link_kind and weight.
        let mut inc_lines: Vec<usize> = inc.iter().map(|&(_, li, _)| li).collect();
        inc_lines.sort_unstable();
        inc_lines.dedup();

        let mut degree = 0usize;
        for &li in &inc_lines {
            let nodes = &lines[li].nodes;
            for (pos, &v) in nodes.iter().enumerate() {
                if v == nid {
                    degree += if pos == 0 || pos + 1 == nodes.len() {
                        1
                    } else {
                        2
                    };
                }
            }
        }

        let touches_bus = distinct_cids.iter().any(|cid| {
            circuit_id_to_idx
                .get(cid)
                .is_some_and(|&ci| circuits[ci].kind.is_substation_bus())
        });

        let mut known_voltages: Vec<i32> = inc_lines
            .iter()
            .filter_map(|&li| lines[li].max_voltage)
            .collect();
        known_voltages.sort_unstable();
        known_voltages.dedup();

        let all_high_conf = distinct_cids.iter().all(|cid| {
            circuit_id_to_idx.get(cid).is_some_and(|&ci| {
                matches!(
                    circuits[ci].kind,
                    SolvedCircuitKind::MappedCircuit | SolvedCircuitKind::SyntheticBusFine
                )
            })
        });

        let (link_kind, weight) = if !touches_bus && degree >= 4 {
            (CircuitLinkKind::UnmarkedCrossing, 1)
        } else if !touches_bus && known_voltages.len() >= 2 {
            (CircuitLinkKind::VoltageMismatch, 1)
        } else if all_high_conf {
            (CircuitLinkKind::SharedNode, 20)
        } else {
            (CircuitLinkKind::SharedNode, 5)
        };

        let hub = distinct_cids[0];
        for &other in &distinct_cids[1..] {
            push_edge(hub, other, link_kind, Some('N'), nid, weight);
        }
    }

    let run_circuits = runs.iter().map(|r| r.circuit_id).collect();

    CircuitSolveOutput {
        circuits,
        members,
        edges,
        line_runs,
        line_run_range,
        run_circuits,
        line_circuits,
        substation_incident_circuits,
        freq_blocked_nodes,
        freq_blocked_subs,
        multi_circuit_ways,
        open_circuit_ways,
        circuit_partitioned_nodes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_line(osm_id: i64, max_voltage: Option<i32>, nodes: &[i64]) -> LineInput {
        LineInput {
            osm_id,
            max_voltage,
            voltage_pretty: max_voltage.map(format_voltage_pretty),
            freq: LineFreq::Hz60,
            frequency_raw: Some("60".to_owned()),
            is_dc: false,
            line_subtype: None,
            operator: None,
            length_km: 15.0,
            lat: 30.65,
            lon: -97.70,
            bbox: [-97.8, 30.6, -97.6, 30.7],
            nodes: nodes.to_vec(),
            in_substation: None,
        }
    }

    #[test]
    fn synthetic_ids_are_negative_deterministic_and_js_safe() {
        let a = synthetic_circuit_id(1, 'W', 123_456_789, 0);
        let b = synthetic_circuit_id(1, 'W', 123_456_789, 0);
        let c = synthetic_circuit_id(1, 'W', 123_456_789, 1);
        let d = synthetic_circuit_id(3, 'W', 123_456_789, 0);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert!(a < 0 && c < 0 && d < 0);
        let max_safe = (1_i64 << 53) - 1;
        assert!(a.abs() <= max_safe);
        assert!(c.abs() <= max_safe);
        assert!(d.abs() <= max_safe);
    }

    #[test]
    fn mapped_circuit_interior_barrier_marks_whole_circuit_open_while_endpoint_barrier_keeps_it_closed() {
        let lines = vec![
            // Circuit 1001: way 10 has interior open switch node 900 -> whole circuit open
            make_line(10, Some(345_000), &[1, 900, 2]),
            // Circuit 1002: way 20 -> way 21 connected at unblocked node 11, open switch 901 at outer endpoint
            make_line(20, Some(345_000), &[10, 11]),
            make_line(21, Some(345_000), &[11, 901]),
            // External way 22 on other side of open switch 901
            make_line(22, Some(345_000), &[901, 12]),
        ];
        let blocked = HashMap::from([
            (900, BarrierKind::Switch),
            (901, BarrierKind::Switch),
        ]);
        let mapped = vec![
            MappedCircuitInput {
                osm_id: 1001,
                rel_kind: MappedRelationKind::Circuit,
                normally_open: false,
                open_reason: None,
                max_voltage: Some(345_000),
                voltage_pretty: Some("345 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![10],
                substation_refs: vec![],
            },
            MappedCircuitInput {
                osm_id: 1002,
                rel_kind: MappedRelationKind::Circuit,
                normally_open: false,
                open_reason: None,
                max_voltage: Some(345_000),
                voltage_pretty: Some("345 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![20, 21],
                substation_refs: vec![],
            },
        ];

        let out = solve_circuits(&lines, &blocked, &HashSet::new(), &[], &mapped);
        let c1001 = out.circuits.iter().find(|c| c.circuit_id == 1001).unwrap();
        assert!(c1001.normally_open);
        assert_eq!(c1001.open_reason, Some(OpenReason::InteriorSwitch));
        assert!(!c1001.is_active_ac());

        let c1002 = out.circuits.iter().find(|c| c.circuit_id == 1002).unwrap();
        assert!(!c1002.normally_open);
        assert_eq!(c1002.open_reason, None);
        assert!(c1002.is_active_ac());

        // Endpoint barrier 901 must NOT create an edge between circuit 1002 and synthetic way 22.
        assert!(out.edges.is_empty());
    }

    #[test]
    fn fine_substation_splits_busbar_at_open_breaker_into_two_buses_and_coarse_substation_bridges() {
        let mut busbar = make_line(100, None, &[10, 11, 900, 12, 13]);
        busbar.line_subtype = Some("busbar".to_owned());
        busbar.in_substation = Some(('W', 5000));

        let lines = vec![
            busbar,
            // Two external lines feeding left & right sides of the split busbar
            make_line(101, Some(138_000), &[1, 10]),
            make_line(102, Some(138_000), &[13, 2]),
            // Two external lines meeting at coarse substation W6000
            make_line(201, Some(230_000), &[20, 21]),
            make_line(202, Some(230_000), &[22, 23]),
        ];
        let blocked = HashMap::from([(900, BarrierKind::Switch)]);
        let subs = vec![
            SubstationInput {
                osm_type: 'W',
                osm_id: 5000,
                name: Some("Fine Yard".to_owned()),
                max_voltage: Some(138_000),
                voltage_pretty: Some("138 kV".to_owned()),
                lat: 30.65,
                lon: -97.70,
                bbox: [-97.71, 30.64, -97.69, 30.66],
                mode: SubstationMode::Fine { has_barriers: true },
                way_ends: vec![(101, Some(false)), (102, Some(true))],
            },
            SubstationInput {
                osm_type: 'W',
                osm_id: 6000,
                name: Some("Coarse Yard".to_owned()),
                max_voltage: Some(230_000),
                voltage_pretty: Some("230 kV".to_owned()),
                lat: 30.70,
                lon: -97.60,
                bbox: [-97.61, 30.69, -97.59, 30.71],
                mode: SubstationMode::Coarse,
                way_ends: vec![(201, Some(false)), (202, Some(true))],
            },
        ];

        let out = solve_circuits(&lines, &blocked, &HashSet::new(), &subs, &[]);

        let fine_buses: Vec<&SolvedCircuit> = out
            .circuits
            .iter()
            .filter(|c| c.kind == SolvedCircuitKind::SyntheticBusFine)
            .collect();
        assert_eq!(fine_buses.len(), 2);
        assert_eq!(fine_buses[0].bus_index, Some(1));
        assert_eq!(fine_buses[0].bus_count, Some(2));
        assert_eq!(
            fine_buses[0].mode_reason,
            Some(SubstationModeReason::InternalWiringWithBarriers)
        );
        assert_eq!(fine_buses[1].bus_index, Some(2));
        assert_eq!(fine_buses[1].bus_count, Some(2));

        let coarse_buses: Vec<&SolvedCircuit> = out
            .circuits
            .iter()
            .filter(|c| c.kind == SolvedCircuitKind::SyntheticBusCoarse)
            .collect();
        assert_eq!(coarse_buses.len(), 1);
        assert_eq!(
            coarse_buses[0].mode_reason,
            Some(SubstationModeReason::NoInternalWiring)
        );
        // Coarse bus connects both external synthetic circuits via SubstationEndpoint edges of weight 1
        let coarse_edges: Vec<&SolvedCircuitEdge> = out
            .edges
            .iter()
            .filter(|e| {
                e.link_kind == CircuitLinkKind::SubstationEndpoint
                    && (e.circuit_a == coarse_buses[0].circuit_id
                        || e.circuit_b == coarse_buses[0].circuit_id)
            })
            .collect();
        assert_eq!(coarse_edges.len(), 2);
        assert!(coarse_edges.iter().all(|e| e.weight == 1));
    }

    #[test]
    fn coarse_substation_suppresses_redundant_shared_node_bypass_edge() {
        // Two external ways meet at a shared node 50 inside coarse substation W7000.
        // Stage 1 must route connectivity strictly through synthetic_bus_coarse (weight 1)
        // without emitting a higher-weight SharedNode bypass edge directly between them.
        let lines = vec![
            make_line(1, Some(230_000), &[10, 50]),
            make_line(2, Some(230_000), &[50, 20]),
        ];
        let subs = vec![SubstationInput {
            osm_type: 'W',
            osm_id: 7000,
            name: Some("Hub Sub".to_owned()),
            max_voltage: Some(230_000),
            voltage_pretty: Some("230 kV".to_owned()),
            lat: 30.65,
            lon: -97.70,
            bbox: [-97.71, 30.64, -97.69, 30.66],
            mode: SubstationMode::Coarse,
            way_ends: vec![(1, Some(false)), (2, Some(true))],
        }];

        let out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &subs, &[]);
        assert_eq!(
            out.circuits
                .iter()
                .filter(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
                .count(),
            2
        );
        assert_eq!(
            out.circuits
                .iter()
                .filter(|c| c.kind == SolvedCircuitKind::SyntheticBusCoarse)
                .count(),
            1
        );
        assert!(
            out.edges
                .iter()
                .all(|e| e.link_kind == CircuitLinkKind::SubstationEndpoint),
            "expected only SubstationEndpoint edges through coarse bus, got {:?}",
            out.edges
        );
        assert_eq!(out.edges.len(), 2);
    }

    #[test]
    fn synthetic_circuit_merges_t_taps_and_records_unmarked_4way_crossing_anomaly() {
        // Two crossing unmapped lines sharing node 50 without line_management=cross ->
        // merged into 1 Option-A synthetic_circuit with an UnmarkedCrossing anomaly at node 50.
        let lines = vec![
            make_line(1, Some(230_000), &[10, 50, 11]),
            make_line(2, Some(230_000), &[20, 50, 21]),
        ];
        let out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &[], &[]);
        let syn: Vec<&SolvedCircuit> = out
            .circuits
            .iter()
            .filter(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
            .collect();
        assert_eq!(syn.len(), 1);
        assert_eq!(syn[0].way_ids, vec![1, 2]);
        assert_eq!(syn[0].anomalies.len(), 1);
        assert_eq!(syn[0].anomalies[0].node_id, 50);
        assert_eq!(syn[0].anomalies[0].kind, AnomalyKind::UnmarkedCrossing);
    }
}
