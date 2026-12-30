use std::collections::{HashMap, HashSet};

use super::seeds::{CORE_MIN_VOLTAGE, Dsu, LineFreq};
pub use super::types::*;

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

pub fn format_voltages_pretty(voltages: impl IntoIterator<Item = i32>) -> Option<String> {
    let mut vals: Vec<i32> = voltages.into_iter().filter(|&v| v > 0).collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_unstable_by(|a, b| b.cmp(a));
    vals.dedup();
    Some(
        vals.into_iter()
            .map(format_voltage_pretty)
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn line_voltages(line: &LineInput) -> Vec<i32> {
    if !line.voltages.is_empty() {
        line.voltages.iter().copied().filter(|&v| v > 0).collect()
    } else {
        line.max_voltage.into_iter().filter(|&v| v > 0).collect()
    }
}

/// True when the non-empty voltage sets of incident ways at a shared node cannot
/// be connected by shared voltage values (i.e. >= 2 disjoint voltage components).
/// A `287 kV; 230 kV` double-circuit tower branching into `287 kV` and `230 kV`
/// ways is connected via the shared-pylon way (not a mismatch), whereas a `287 kV`
/// way directly touching a `230 kV` way has 2 disjoint components (mismatch).
fn has_voltage_mismatch<'a>(ways: impl IntoIterator<Item = &'a LineInput>) -> bool {
    let sets: Vec<Vec<i32>> = ways
        .into_iter()
        .map(line_voltages)
        .filter(|s| !s.is_empty())
        .collect();
    if sets.len() < 2 {
        return false;
    }
    let mut dsu = Dsu::new(sets.len());
    for i in 0..sets.len() {
        for j in (i + 1)..sets.len() {
            if sets[i].iter().any(|v| sets[j].contains(v)) {
                dsu.union(i, j);
            }
        }
    }
    let root0 = dsu.find(0);
    (1..sets.len()).any(|i| dsu.find(i) != root0)
}

fn push_line_voltages(dst: &mut Vec<i32>, line: &LineInput) {
    if !line.voltages.is_empty() {
        dst.extend(line.voltages.iter().copied());
    } else if let Some(v) = line.max_voltage {
        dst.push(v);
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
) -> Option<(BarrierKind, i64)> {
    if member_line_indices.is_empty() || blocked_nodes.is_empty() {
        return None;
    }

    let mut blocked_way_count: HashMap<i64, (usize, BarrierKind)> = HashMap::new();
    let mut any_blocked: Option<(BarrierKind, i64)> = None;

    for &line_idx in member_line_indices {
        let nodes = &lines[line_idx].nodes;
        let len = nodes.len();
        let mut seen_in_way: HashSet<i64> = HashSet::new();
        for (pos, &nid) in nodes.iter().enumerate() {
            if let Some(&bkind) = blocked_nodes.get(&nid) {
                if any_blocked.is_none() {
                    any_blocked = Some((bkind, nid));
                }
                if pos > 0 && pos + 1 < len {
                    return Some((bkind, nid));
                }
                if seen_in_way.insert(nid) {
                    let entry = blocked_way_count.entry(nid).or_insert((0, bkind));
                    entry.0 += 1;
                    if entry.0 >= 2 {
                        return Some((entry.1, nid));
                    }
                }
            }
        }
    }

    if member_line_indices.len() >= 2
        && let Some((bkind, nid)) = any_blocked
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
            return Some((bkind, nid));
        }
    }

    None
}

type SubKey = (char, i64);
type BoundarySplit = (i64, SubKey);

struct OpenRun {
    start: usize,
    geom_start: usize,
    sub: Option<SubKey>,
    bnds: Vec<BoundarySplit>,
}

struct Stage1Ctx<'a> {
    lines: &'a [LineInput],
    blocked_nodes: &'a HashMap<i64, BarrierKind>,
    crossing_nodes: &'a HashSet<i64>,
    substations: &'a [SubstationInput],
    way_to_idx: HashMap<i64, usize>,
    sub_by_key: HashMap<(char, i64), usize>,
    used_ids: HashSet<i64>,
    circuits: Vec<SolvedCircuit>,
    circuit_id_to_idx: HashMap<i64, usize>,
    members: Vec<SolvedCircuitMember>,
    edges: Vec<SolvedCircuitEdge>,
    seen_edges: HashSet<(i64, i64, CircuitLinkKind, i64)>,
    solved_substations: Vec<SolvedSubstation>,

    // Mapped-circuit & open-circuit way coverage
    line_active_mapped: Vec<Vec<i64>>,
    line_active_dc_mapped: Vec<Vec<i64>>,
    line_open_ac: Vec<Vec<i64>>,
    line_has_open_mapped: Vec<bool>,
    line_all_mapped_circuits: Vec<Vec<i64>>,
    line_is_multi_mapped: Vec<bool>,
    multi_interior_nodes: HashSet<i64>,
    multi_any_nodes: HashSet<i64>,

    // Unmapped runs & substation terminal lookup
    runs: Vec<WayRun>,
    line_runs: Vec<(usize, usize)>,
    line_run_range: Vec<(usize, usize)>,
    run_boundary_splits: HashMap<usize, Vec<BoundarySplit>>,
    sub_terminal_nodes: HashSet<i64>,
    way_end_subs: HashMap<(usize, bool), Vec<usize>>,
    fine_sub_runs: HashMap<(char, i64), Vec<usize>>,
    fine_sub_internal_nodes: HashSet<i64>,

    // Coarse-substation bypass suppression & substation incident map
    substation_incident_circuits: HashMap<(char, i64), Vec<i64>>,
    coarse_bus_members: HashMap<i64, HashSet<i64>>,
    coarse_sub_terminal_buses: HashMap<i64, Vec<i64>>,

    // Counters
    freq_blocked_nodes: usize,
    freq_blocked_subs: usize,
    multi_circuit_ways: usize,
    open_circuit_ways: usize,
    circuit_partitioned_nodes: usize,
}

impl<'a> Stage1Ctx<'a> {
    fn new(
        lines: &'a [LineInput],
        blocked_nodes: &'a HashMap<i64, BarrierKind>,
        crossing_nodes: &'a HashSet<i64>,
        substations: &'a [SubstationInput],
        mapped_len: usize,
    ) -> Self {
        let n = lines.len();
        let mut way_to_idx = HashMap::with_capacity(n);
        for (idx, l) in lines.iter().enumerate() {
            way_to_idx.insert(l.osm_id, idx);
        }
        let mut sub_by_key = HashMap::with_capacity(substations.len());
        for (idx, s) in substations.iter().enumerate() {
            sub_by_key.insert((s.osm_type, s.osm_id), idx);
        }
        Self {
            lines,
            blocked_nodes,
            crossing_nodes,
            substations,
            way_to_idx,
            sub_by_key,
            used_ids: HashSet::with_capacity(mapped_len + n),
            circuits: Vec::new(),
            circuit_id_to_idx: HashMap::new(),
            members: Vec::new(),
            edges: Vec::new(),
            seen_edges: HashSet::new(),
            solved_substations: Vec::with_capacity(substations.len()),
            line_active_mapped: vec![Vec::new(); n],
            line_active_dc_mapped: vec![Vec::new(); n],
            line_open_ac: vec![Vec::new(); n],
            line_has_open_mapped: vec![false; n],
            line_all_mapped_circuits: vec![Vec::new(); n],
            line_is_multi_mapped: vec![false; n],
            multi_interior_nodes: HashSet::new(),
            multi_any_nodes: HashSet::new(),
            runs: Vec::new(),
            line_runs: Vec::new(),
            line_run_range: vec![(0, 0); n],
            run_boundary_splits: HashMap::new(),
            sub_terminal_nodes: HashSet::new(),
            way_end_subs: HashMap::new(),
            fine_sub_runs: HashMap::new(),
            fine_sub_internal_nodes: HashSet::new(),
            substation_incident_circuits: HashMap::with_capacity(substations.len()),
            coarse_bus_members: HashMap::new(),
            coarse_sub_terminal_buses: HashMap::new(),
            freq_blocked_nodes: 0,
            freq_blocked_subs: 0,
            multi_circuit_ways: 0,
            open_circuit_ways: 0,
            circuit_partitioned_nodes: 0,
        }
    }

    fn run_length_km(&self, ridx: usize) -> f64 {
        let r = &self.runs[ridx];
        let l = &self.lines[r.line_idx];
        let (rs, re) = self.line_run_range[r.line_idx];
        if re - rs <= 1 {
            return l.length_km;
        }
        let total_segs = l.nodes.len().saturating_sub(1);
        if total_segs == 0 {
            return l.length_km / (re - rs).max(1) as f64;
        }
        let run_segs = r.geom_end.saturating_sub(r.geom_start);
        l.length_km * (run_segs as f64 / total_segs as f64)
    }

    fn push_edge(
        &mut self,
        a: i64,
        b: i64,
        kind: CircuitLinkKind,
        via_type: Option<char>,
        via_id: i64,
        weight: u32,
    ) {
        if a == b {
            return;
        }
        let (ca, cb) = if a < b { (a, b) } else { (b, a) };
        if self.seen_edges.insert((ca, cb, kind, via_id)) {
            self.edges.push(SolvedCircuitEdge {
                circuit_a: ca,
                circuit_b: cb,
                link_kind: kind,
                via_osm_type: via_type,
                via_osm_id: via_id,
                weight,
                is_intertie: false,
            });
        }
    }

    /// Pass 1: Resolve explicit OSM `power=circuit` / `route=power` relations atomically.
    fn resolve_mapped_circuits(&mut self, mapped_circuits: &[MappedCircuitInput]) {
        let mut mapped_sorted: Vec<&MappedCircuitInput> = mapped_circuits.iter().collect();
        mapped_sorted.sort_unstable_by_key(|c| c.osm_id);

        // Count how many mapped circuits share each way so a `normally_open` /
        // `switchable` way only propagates atomically onto a single-circuit
        // mapped relation (never opening an unrelated closed circuit sharing a pylon).
        let mut way_mapped_count: HashMap<i64, usize> = HashMap::new();
        for mc in &mapped_sorted {
            let mut seen_ways: HashSet<i64> = HashSet::new();
            for &wid in &mc.way_ids {
                if seen_ways.insert(wid) {
                    *way_mapped_count.entry(wid).or_insert(0) += 1;
                }
            }
        }

        for mc in mapped_sorted {
            if !self.used_ids.insert(mc.osm_id) {
                continue;
            }
            let mut member_line_indices: Vec<usize> = mc
                .way_ids
                .iter()
                .filter_map(|wid| self.way_to_idx.get(wid).copied())
                .collect();
            member_line_indices.sort_unstable();
            member_line_indices.dedup();

            let is_dc_circuit = mc.is_dc || mc.freq == LineFreq::Dc;
            let is_non_ac =
                is_dc_circuit || matches!(mc.freq, LineFreq::Traction | LineFreq::Mixed);
            let is_sub_40kv = mc.max_voltage.is_some_and(|v| v < CORE_MIN_VOLTAGE);
            let eligible_bulk_ac = !is_non_ac && !is_sub_40kv && !member_line_indices.is_empty();
            let eligible_bulk_dc = is_dc_circuit && !is_sub_40kv && !member_line_indices.is_empty();

            let (way_freq, way_freq_conflict) = merge_freq(
                member_line_indices
                    .iter()
                    .map(|&li| self.lines[li].freq)
                    .chain(std::iter::once(mc.freq)),
            );
            let eff_freq = if mc.freq != LineFreq::Unknown {
                mc.freq
            } else {
                way_freq
            };

            let mut non_bridging = mc.non_bridging;
            let mut non_bridging_reason = mc.non_bridging_reason.or(if mc.non_bridging {
                Some(NonBridgingReason::TaggedOpen)
            } else {
                None
            });

            let mut non_bridging_via_node_id = None;
            if (eligible_bulk_ac || eligible_bulk_dc) && !non_bridging {
                if let Some(open_line) =
                    member_line_indices
                        .iter()
                        .map(|&li| &self.lines[li])
                        .find(|l| {
                            l.is_non_bridging()
                                && way_mapped_count.get(&l.osm_id).copied().unwrap_or(0) == 1
                        })
                {
                    non_bridging = true;
                    non_bridging_reason = Some(if open_line.is_switchable {
                        NonBridgingReason::TaggedSwitchable
                    } else {
                        NonBridgingReason::TaggedOpen
                    });
                } else if eligible_bulk_ac && way_freq_conflict {
                    non_bridging = true;
                    non_bridging_reason = Some(NonBridgingReason::FrequencyConflict);
                } else if eligible_bulk_ac
                    && let Some((bkind, nid)) = detect_mapped_circuit_interior_barrier(
                        &member_line_indices,
                        self.lines,
                        self.blocked_nodes,
                    )
                {
                    non_bridging = true;
                    non_bridging_reason = Some(NonBridgingReason::from_barrier(bkind));
                    non_bridging_via_node_id = Some(nid);
                }
            }

            let mut length_km = 0.0;
            let mut max_voltage = mc.max_voltage;
            let mut bbox: Option<[f64; 4]> = None;
            let mut lat_sum = 0.0;
            let mut lon_sum = 0.0;
            let mut coord_count = 0usize;
            let mut anchor_osm_id = i64::MAX;
            let mut way_ids_present = Vec::with_capacity(member_line_indices.len());

            let mut member_voltages = Vec::new();
            for &li in &member_line_indices {
                let l = &self.lines[li];
                length_km += l.length_km;
                if max_voltage.is_none() || l.max_voltage > max_voltage {
                    max_voltage = max_voltage.or(l.max_voltage);
                }
                push_line_voltages(&mut member_voltages, l);
                merge_bbox(&mut bbox, l.bbox);
                lat_sum += l.lat;
                lon_sum += l.lon;
                coord_count += 1;
                anchor_osm_id = anchor_osm_id.min(l.osm_id);
                way_ids_present.push(l.osm_id);
            }

            let mut sub_names = mc.substation_names.clone();
            for &(stype, sid) in &mc.substation_refs {
                if let Some(&sidx) = self.sub_by_key.get(&(stype, sid)) {
                    let s = &self.substations[sidx];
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
            sub_names.dedup();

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
                .or_else(|| format_voltages_pretty(member_voltages))
                .or_else(|| max_voltage.map(format_voltage_pretty));

            let cidx = self.circuits.len();
            self.circuits.push(SolvedCircuit {
                circuit_id: mc.osm_id,
                kind: SolvedCircuitKind::MappedCircuit,
                mode_reason: None,
                non_bridging,
                non_bridging_reason,
                non_bridging_via_node_id,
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
                effective_km: 0.0,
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
            self.circuit_id_to_idx.insert(mc.osm_id, cidx);

            for &li in &member_line_indices {
                self.line_all_mapped_circuits[li].push(mc.osm_id);
                self.members.push(SolvedCircuitMember {
                    circuit_id: mc.osm_id,
                    member_kind: 'L',
                    osm_type: 'W',
                    osm_id: self.lines[li].osm_id,
                    part_idx: -1,
                });
                if eligible_bulk_ac {
                    if non_bridging {
                        self.line_has_open_mapped[li] = true;
                        self.line_open_ac[li].push(mc.osm_id);
                    } else {
                        self.line_active_mapped[li].push(mc.osm_id);
                    }
                } else if eligible_bulk_dc {
                    if non_bridging {
                        self.line_has_open_mapped[li] = true;
                    } else {
                        self.line_active_dc_mapped[li].push(mc.osm_id);
                    }
                }
            }
            for &(stype, sid) in &mc.substation_refs {
                self.members.push(SolvedCircuitMember {
                    circuit_id: mc.osm_id,
                    member_kind: 'S',
                    osm_type: stype,
                    osm_id: sid,
                    part_idx: -1,
                });
            }
        }

        for idx in 0..self.lines.len() {
            if self.line_active_mapped[idx].len() >= 2 {
                self.line_is_multi_mapped[idx] = true;
                self.multi_circuit_ways += 1;
                let nodes = &self.lines[idx].nodes;
                for (pos, &nid) in nodes.iter().enumerate() {
                    if !self.blocked_nodes.contains_key(&nid) && !self.crossing_nodes.contains(&nid)
                    {
                        self.multi_any_nodes.insert(nid);
                        if pos > 0 && pos + 1 < nodes.len() {
                            self.multi_interior_nodes.insert(nid);
                        }
                    }
                }
            } else if self.line_active_mapped[idx].is_empty() && self.line_has_open_mapped[idx] {
                self.open_circuit_ways += 1;
            }
        }
    }

    /// Pass 2: Split unmapped AC and DC ways at interior blocked nodes (and at
    /// `Detailed` substation boundaries for unsplit lines carrying internal
    /// substation topology) into runs, and index substation terminal nodes.
    fn split_unmapped_ways(&mut self) {
        let mut node_way_count: HashMap<i64, usize> = HashMap::new();
        for l in self.lines {
            if l.is_dc {
                continue;
            }
            let mut seen_in_way: HashSet<i64> = HashSet::with_capacity(l.nodes.len());
            for &nid in &l.nodes {
                if !self.crossing_nodes.contains(&nid) && seen_in_way.insert(nid) {
                    *node_way_count.entry(nid).or_insert(0) += 1;
                }
            }
        }

        for (idx, l) in self.lines.iter().enumerate() {
            if !self.line_active_mapped[idx].is_empty()
                || !self.line_active_dc_mapped[idx].is_empty()
                || self.line_has_open_mapped[idx]
                || l.is_non_bridging()
            {
                continue;
            }
            if matches!(l.freq, LineFreq::Traction | LineFreq::Mixed) {
                continue;
            }
            if l.is_dc {
                if l.max_voltage.is_none_or(|v| v < CORE_MIN_VOLTAGE) {
                    continue;
                }
            } else if l.in_substation.is_none()
                && l.max_voltage.is_none_or(|v| v < CORE_MIN_VOLTAGE)
            {
                continue;
            }

            let is_barrier_for_line = |nid: &i64| -> bool {
                match self.blocked_nodes.get(nid) {
                    Some(BarrierKind::OpaqueConverterYard) => !l.is_dc,
                    Some(_) => true,
                    None => false,
                }
            };

            let qualified_spans: Vec<SubstationBoundarySpan> =
                if !l.is_dc && l.in_substation.is_none() && !l.sub_spans.is_empty() {
                    l.sub_spans
                        .iter()
                        .copied()
                        .filter(|span| {
                            if span.end_idx <= span.start_idx
                                || (span.start_idx == 0 && span.end_idx + 1 >= l.nodes.len())
                            {
                                return false;
                            }
                            if span.has_interior_equip {
                                return true;
                            }
                            let lo = span.start_idx.max(1);
                            let hi = span.end_idx.min(l.nodes.len().saturating_sub(2));
                            if lo > hi {
                                return false;
                            }
                            (lo..=hi).any(|pos| {
                                let nid = l.nodes[pos];
                                node_way_count.get(&nid).copied().unwrap_or(0) > 1
                                    || self.blocked_nodes.contains_key(&nid)
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };

            let node_sub_at = |pos: usize| -> Option<(char, i64)> {
                if l.in_substation.is_some() {
                    return l.in_substation;
                }
                qualified_spans
                    .iter()
                    .find(|s| pos >= s.start_idx && pos <= s.end_idx)
                    .map(|s| s.sub_key)
            };

            type RawRun = (
                usize,
                usize,
                usize,
                usize,
                bool,
                bool,
                Option<SubKey>,
                Vec<BoundarySplit>,
            );

            let run_range_start = self.line_runs.len();
            let mut raw_runs: Vec<RawRun> = Vec::new();
            if l.nodes.is_empty() {
                raw_runs.push((0, 0, 0, 0, true, true, l.in_substation, Vec::new()));
            } else {
                let mut cur: Option<OpenRun> = None;
                let mut pending_geom_start: Option<usize> = None;

                for (pos, &nid) in l.nodes.iter().enumerate() {
                    if is_barrier_for_line(&nid) {
                        if let Some(open) = cur.take() {
                            raw_runs.push((
                                open.start,
                                pos,
                                open.geom_start,
                                pos,
                                open.start == 0,
                                false,
                                open.sub,
                                open.bnds,
                            ));
                        }
                        pending_geom_start = Some(pos);
                        continue;
                    }
                    let pos_sub = node_sub_at(pos);
                    match cur {
                        None => {
                            let gs = pending_geom_start.take().unwrap_or(pos);
                            cur = Some(OpenRun {
                                start: pos,
                                geom_start: gs,
                                sub: pos_sub,
                                bnds: Vec::new(),
                            });
                        }
                        Some(mut open) if open.sub != pos_sub => match (open.sub, pos_sub) {
                            (None, Some(sub_key)) => {
                                open.bnds.push((nid, sub_key));
                                raw_runs.push((
                                    open.start,
                                    pos + 1,
                                    open.geom_start,
                                    pos,
                                    open.start == 0,
                                    false,
                                    None,
                                    open.bnds,
                                ));
                                cur = Some(OpenRun {
                                    start: pos,
                                    geom_start: pos,
                                    sub: Some(sub_key),
                                    bnds: vec![(nid, sub_key)],
                                });
                            }
                            (Some(sub_key), None) => {
                                let bpos = pos - 1;
                                let bnid = l.nodes[bpos];
                                open.bnds.push((bnid, sub_key));
                                raw_runs.push((
                                    open.start,
                                    pos,
                                    open.geom_start,
                                    bpos,
                                    open.start == 0,
                                    false,
                                    Some(sub_key),
                                    open.bnds,
                                ));
                                cur = Some(OpenRun {
                                    start: bpos,
                                    geom_start: bpos,
                                    sub: None,
                                    bnds: vec![(bnid, sub_key)],
                                });
                            }
                            (Some(sub_a), Some(sub_b)) => {
                                raw_runs.push((
                                    open.start,
                                    pos + 1,
                                    open.geom_start,
                                    pos,
                                    open.start == 0,
                                    false,
                                    Some(sub_a),
                                    open.bnds,
                                ));
                                cur = Some(OpenRun {
                                    start: pos,
                                    geom_start: pos,
                                    sub: Some(sub_b),
                                    bnds: Vec::new(),
                                });
                            }
                            (None, None) => unreachable!(),
                        },
                        Some(open) => {
                            cur = Some(open);
                        }
                    }
                }
                if let Some(open) = cur {
                    raw_runs.push((
                        open.start,
                        l.nodes.len(),
                        open.geom_start,
                        l.nodes.len() - 1,
                        open.start == 0,
                        true,
                        open.sub,
                        open.bnds,
                    ));
                }
            }

            for (
                local_run_idx,
                (start, end, geom_start, geom_end, is_start, is_end, in_sub, bnds),
            ) in raw_runs.into_iter().enumerate()
            {
                let global_idx = self.runs.len();
                if !bnds.is_empty() {
                    self.run_boundary_splits.insert(global_idx, bnds);
                }
                self.line_runs.push((geom_start, geom_end));
                self.runs.push(WayRun {
                    line_idx: idx,
                    run_idx: local_run_idx,
                    start,
                    end,
                    geom_start,
                    geom_end,
                    is_start,
                    is_end,
                    in_substation: in_sub,
                    circuit_id: None,
                });
            }
            self.line_run_range[idx] = (run_range_start, self.line_runs.len());
        }

        for (sidx, sub) in self.substations.iter().enumerate() {
            for &(wid, is_start) in &sub.way_ends {
                let Some(&line_idx) = self.way_to_idx.get(&wid) else {
                    continue;
                };
                let nodes = &self.lines[line_idx].nodes;
                let mut record_end = |at_start: bool| {
                    self.way_end_subs
                        .entry((line_idx, at_start))
                        .or_default()
                        .push(sidx);
                    let end_node = if at_start {
                        nodes.first()
                    } else {
                        nodes.last()
                    };
                    if let Some(&nid) = end_node {
                        self.sub_terminal_nodes.insert(nid);
                    }
                };
                match is_start {
                    Some(true) => record_end(true),
                    Some(false) => record_end(false),
                    None => {
                        record_end(true);
                        record_end(false);
                    }
                }
            }
        }
    }

    /// Pass 3: Synthesize electrical bus islands (`synthetic_bus_fine`) inside
    /// finely mapped substations.
    fn synthesize_fine_substation_buses(&mut self) {
        for (run_global_idx, r) in self.runs.iter().enumerate() {
            if let Some(sub_key) = r.in_substation {
                self.fine_sub_runs
                    .entry(sub_key)
                    .or_default()
                    .push(run_global_idx);
                for &nid in &self.lines[r.line_idx].nodes[r.start..r.end] {
                    if !self.crossing_nodes.contains(&nid) {
                        self.fine_sub_internal_nodes.insert(nid);
                    }
                }
            }
        }

        for sub in self.substations {
            if sub.detail != SubstationDetail::Detailed || sub.role == SubstationRole::Transition {
                continue;
            }
            let Some(sub_run_indices) = self.fine_sub_runs.get(&(sub.osm_type, sub.osm_id)) else {
                continue;
            };
            if sub_run_indices.is_empty() {
                continue;
            }

            let mut dsu = Dsu::new(sub_run_indices.len());
            let mut node_to_local: HashMap<i64, Vec<usize>> = HashMap::new();
            for (local_i, &ridx) in sub_run_indices.iter().enumerate() {
                let r = &self.runs[ridx];
                for &nid in &self.lines[r.line_idx].nodes[r.start..r.end] {
                    if !self.crossing_nodes.contains(&nid) {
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
                if has_freq_conflict_iter(
                    inc.iter()
                        .map(|&li| self.lines[self.runs[sub_run_indices[li]].line_idx].freq),
                ) {
                    self.freq_blocked_nodes += 1;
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

            let mut island_list: Vec<(Option<i32>, i64, usize, Vec<usize>)> = islands
                .into_values()
                .map(|mut rlist| {
                    rlist.sort_unstable_by_key(|&ri| {
                        (
                            self.lines[self.runs[ri].line_idx].osm_id,
                            self.runs[ri].run_idx,
                        )
                    });
                    let max_v = rlist
                        .iter()
                        .filter_map(|&ri| self.lines[self.runs[ri].line_idx].max_voltage)
                        .max();
                    let anchor_way = self.lines[self.runs[rlist[0]].line_idx].osm_id;
                    let anchor_run = self.runs[rlist[0]].run_idx;
                    (max_v, anchor_way, anchor_run, rlist)
                })
                .collect();
            island_list.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });

            let bus_count = i32::try_from(island_list.len()).unwrap_or(i32::MAX);
            let mode_reason = match (sub.has_internal_wiring, sub.has_barriers) {
                (true, true) => SubstationModeReason::InternalWiringWithBarriers,
                (false, true) => SubstationModeReason::BarriersPresent,
                _ => SubstationModeReason::InternalWiring,
            };

            for (bus_pos, (island_max_v, anchor_way, anchor_run, rlist)) in
                island_list.into_iter().enumerate()
            {
                let cid = alloc_synthetic_id(
                    &mut self.used_ids,
                    2,
                    sub.osm_type,
                    sub.osm_id ^ anchor_way.rotate_left(13),
                    anchor_run as i64,
                );

                let mut length_km = 0.0;
                let mut bbox: Option<[f64; 4]> = Some(sub.bbox);
                let mut way_ids_set = Vec::new();
                let mut way_runs_list = Vec::with_capacity(rlist.len());
                let mut freqs = Vec::with_capacity(rlist.len());
                let mut freq_raw: Option<String> = None;
                let mut island_voltages = Vec::new();
                let mut anomalies: Vec<CircuitAnomaly> = Vec::new();
                let mut seen_anom_nodes: HashSet<i64> = HashSet::new();

                for &ridx in &rlist {
                    self.runs[ridx].circuit_id = Some(cid);
                    let li = self.runs[ridx].line_idx;
                    let l = &self.lines[li];
                    length_km += self.run_length_km(ridx);
                    push_line_voltages(&mut island_voltages, l);
                    if l.in_substation.is_some() {
                        merge_bbox(&mut bbox, l.bbox);
                    }
                    way_ids_set.push(l.osm_id);
                    way_runs_list.push((li, self.runs[ridx].run_idx));
                    freqs.push(l.freq);
                    if freq_raw.is_none() {
                        freq_raw = l.frequency_raw.clone();
                    }
                    if let Some(bnds) = self.run_boundary_splits.get(&ridx) {
                        for &(bnid, _) in bnds {
                            if seen_anom_nodes.insert(bnid) {
                                anomalies.push(CircuitAnomaly {
                                    node_id: bnid,
                                    kind: AnomalyKind::UnsplitSubstationLine,
                                    incident_ways: vec![l.osm_id],
                                });
                            }
                        }
                    }
                }
                way_ids_set.sort_unstable();
                way_ids_set.dedup();
                anomalies.sort_unstable_by_key(|a| a.node_id);

                let (eff_freq, _) = merge_freq(freqs);
                let max_voltage = island_max_v.or(sub.max_voltage);
                let voltage_pretty = format_voltages_pretty(island_voltages)
                    .or_else(|| sub.voltage_pretty.clone())
                    .or_else(|| max_voltage.map(format_voltage_pretty));
                let anchor_li = self.runs[rlist[0]].line_idx;
                let anchor_is_split =
                    (self.line_run_range[anchor_li].1 - self.line_run_range[anchor_li].0) > 1;

                let cidx = self.circuits.len();
                self.circuits.push(SolvedCircuit {
                    circuit_id: cid,
                    kind: SolvedCircuitKind::SyntheticBusFine,
                    mode_reason: Some(mode_reason),
                    non_bridging: false,
                    non_bridging_reason: None,
                    non_bridging_via_node_id: None,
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
                    effective_km: 0.0,
                    lat: sub.lat,
                    lon: sub.lon,
                    bbox: bbox.unwrap_or(sub.bbox),
                    substation_names: sub.name.clone().into_iter().collect(),
                    anchor_osm_id: anchor_way,
                    anchor_is_split,
                    way_ids: way_ids_set,
                    way_runs: way_runs_list,
                    anomalies,
                });
                self.circuit_id_to_idx.insert(cid, cidx);
                self.members.push(SolvedCircuitMember {
                    circuit_id: cid,
                    member_kind: 'S',
                    osm_type: sub.osm_type,
                    osm_id: sub.osm_id,
                    part_idx: -1,
                });
            }
        }
    }

    /// Pass 4: Synthesize inter-substation circuits (`synthetic_circuit`, Option A)
    /// over unmapped external runs, recording internal anomalies for weighted min-cut.
    fn synthesize_inter_substation_circuits(&mut self) {
        let ext_run_indices: Vec<usize> = (0..self.runs.len())
            .filter(|&ri| {
                self.runs[ri].circuit_id.is_none()
                    && !self.lines[self.runs[ri].line_idx].is_dc
                    && self.runs[ri].in_substation.is_none()
            })
            .collect();
        if ext_run_indices.is_empty() {
            return;
        }

        let mut ext_dsu = Dsu::new(ext_run_indices.len());
        let mut ext_node_to_local: HashMap<i64, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in ext_run_indices.iter().enumerate() {
            let r = &self.runs[ridx];
            for &nid in &self.lines[r.line_idx].nodes[r.start..r.end] {
                if !self.crossing_nodes.contains(&nid) {
                    ext_node_to_local.entry(nid).or_default().push(local_i);
                }
            }
        }

        let mut mapped_circuit_nodes: HashSet<i64> = HashSet::new();
        for (li, cids) in self.line_active_mapped.iter().enumerate() {
            if !cids.is_empty() {
                for &nid in &self.lines[li].nodes {
                    if !self.blocked_nodes.contains_key(&nid) && !self.crossing_nodes.contains(&nid)
                    {
                        mapped_circuit_nodes.insert(nid);
                    }
                }
            }
        }

        let mut node_anomalies: Vec<(usize, CircuitAnomaly)> = Vec::new();
        for (nid, mut inc) in ext_node_to_local {
            inc.sort_unstable();
            inc.dedup();
            if inc.len() < 2
                || self.sub_terminal_nodes.contains(&nid)
                || self.fine_sub_internal_nodes.contains(&nid)
                || self.multi_any_nodes.contains(&nid)
                || mapped_circuit_nodes.contains(&nid)
            {
                continue;
            }
            if has_freq_conflict_iter(
                inc.iter()
                    .map(|&li| self.lines[self.runs[ext_run_indices[li]].line_idx].freq),
            ) {
                self.freq_blocked_nodes += 1;
                continue;
            }

            if let Some(anom) = self.detect_synthetic_node_anomaly(nid, &inc, &ext_run_indices) {
                node_anomalies.push((inc[0], anom));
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
            ext_comps
                .entry(ext_dsu.find(local_i))
                .or_default()
                .push(ridx);
        }

        let mut comp_list: Vec<(usize, Vec<usize>)> = ext_comps.into_iter().collect();
        for (_, rlist) in &mut comp_list {
            rlist.sort_unstable_by_key(|&ri| {
                (
                    self.lines[self.runs[ri].line_idx].osm_id,
                    self.runs[ri].run_idx,
                )
            });
        }
        comp_list.sort_by_key(|(_, rlist)| {
            (
                self.lines[self.runs[rlist[0]].line_idx].osm_id,
                self.runs[rlist[0]].run_idx,
            )
        });

        for (root, rlist) in comp_list {
            let anchor_line_idx = self.runs[rlist[0]].line_idx;
            let anchor_way = self.lines[anchor_line_idx].osm_id;
            let anchor_run = self.runs[rlist[0]].run_idx;
            let cid = alloc_synthetic_id(&mut self.used_ids, 1, 'W', anchor_way, anchor_run as i64);

            let mut length_km = 0.0;
            let mut max_voltage: Option<i32> = None;
            let mut comp_voltages = Vec::new();
            let mut bbox: Option<[f64; 4]> = None;
            let mut lat_sum = 0.0;
            let mut lon_sum = 0.0;
            let mut way_ids_set = Vec::with_capacity(rlist.len());
            let mut way_runs_list = Vec::with_capacity(rlist.len());
            let mut freqs = Vec::with_capacity(rlist.len());
            let mut freq_raw: Option<String> = None;
            let mut touched_sub_indices = Vec::new();
            let mut anomalies = anomalies_by_root.remove(&root).unwrap_or_default();
            let mut seen_anom_nodes: HashSet<i64> = anomalies.iter().map(|a| a.node_id).collect();

            for &ridx in &rlist {
                self.runs[ridx].circuit_id = Some(cid);
                let li = self.runs[ridx].line_idx;
                let l = &self.lines[li];
                length_km += self.run_length_km(ridx);
                max_voltage = match (max_voltage, l.max_voltage) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                push_line_voltages(&mut comp_voltages, l);
                merge_bbox(&mut bbox, l.bbox);
                lat_sum += l.lat;
                lon_sum += l.lon;
                way_ids_set.push(l.osm_id);
                way_runs_list.push((li, self.runs[ridx].run_idx));
                freqs.push(l.freq);
                if freq_raw.is_none() {
                    freq_raw = l.frequency_raw.clone();
                }

                if self.runs[ridx].is_start
                    && let Some(slist) = self.way_end_subs.get(&(li, true))
                {
                    touched_sub_indices.extend(slist.iter().copied());
                }
                if self.runs[ridx].is_end
                    && let Some(slist) = self.way_end_subs.get(&(li, false))
                {
                    touched_sub_indices.extend(slist.iter().copied());
                }
                if let Some(bnds) = self.run_boundary_splits.get(&ridx) {
                    for &(bnid, sub_key) in bnds {
                        if let Some(&sidx) = self.sub_by_key.get(&sub_key) {
                            touched_sub_indices.push(sidx);
                        }
                        if seen_anom_nodes.insert(bnid) {
                            anomalies.push(CircuitAnomaly {
                                node_id: bnid,
                                kind: AnomalyKind::UnsplitSubstationLine,
                                incident_ways: vec![l.osm_id],
                            });
                        }
                    }
                }
            }
            way_ids_set.sort_unstable();
            way_ids_set.dedup();
            touched_sub_indices.sort_unstable();
            touched_sub_indices.dedup();
            anomalies.sort_unstable_by_key(|a| a.node_id);

            let mut sub_names = Vec::new();
            for sidx in &touched_sub_indices {
                let s = &self.substations[*sidx];
                if let Some(ref name) = s.name
                    && !name.is_empty()
                    && !sub_names.contains(name)
                {
                    sub_names.push(name.clone());
                }
                self.members.push(SolvedCircuitMember {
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
            let anchor_is_split = (self.line_run_range[anchor_line_idx].1
                - self.line_run_range[anchor_line_idx].0)
                > 1;

            let cidx = self.circuits.len();
            self.circuits.push(SolvedCircuit {
                circuit_id: cid,
                kind: SolvedCircuitKind::SyntheticCircuit,
                mode_reason: None,
                non_bridging: false,
                non_bridging_reason: None,
                non_bridging_via_node_id: None,
                substation_osm_type: None,
                substation_osm_id: None,
                bus_index: None,
                bus_count: None,
                max_voltage,
                voltage_pretty: format_voltages_pretty(comp_voltages)
                    .or_else(|| max_voltage.map(format_voltage_pretty)),
                freq: eff_freq,
                frequency_raw: freq_raw,
                is_dc: false,
                length_km: (length_km * 10.0).round() / 10.0,
                effective_km: 0.0,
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
            self.circuit_id_to_idx.insert(cid, cidx);
        }
    }

    /// Pass 4b: Synthesize unmapped bulk DC circuits (`synthetic_circuit`, `is_dc = true`)
    /// so HVDC corridors are first-class Stage 1 graph nodes.
    fn synthesize_dc_circuits(&mut self) {
        let dc_run_indices: Vec<usize> = (0..self.runs.len())
            .filter(|&ri| {
                self.runs[ri].circuit_id.is_none() && self.lines[self.runs[ri].line_idx].is_dc
            })
            .collect();
        if dc_run_indices.is_empty() {
            return;
        }

        let mut dc_dsu = Dsu::new(dc_run_indices.len());
        let mut normal_inc: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut crossing_ends: HashMap<i64, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in dc_run_indices.iter().enumerate() {
            let r = &self.runs[ridx];
            let nodes = &self.lines[r.line_idx].nodes;
            let first = nodes.first().copied();
            let last = nodes.last().copied();
            for &nid in &nodes[r.start..r.end] {
                if self.crossing_nodes.contains(&nid) {
                    if first == Some(nid) || last == Some(nid) {
                        crossing_ends.entry(nid).or_default().push(local_i);
                    }
                    continue;
                }
                normal_inc.entry(nid).or_default().push(local_i);
            }
        }

        let mut mapped_dc_nodes: HashSet<i64> = HashSet::new();
        for (li, cids) in self.line_active_dc_mapped.iter().enumerate() {
            if !cids.is_empty() {
                for &nid in &self.lines[li].nodes {
                    if !self.crossing_nodes.contains(&nid) {
                        mapped_dc_nodes.insert(nid);
                    }
                }
            }
        }

        for (nid, mut inc) in normal_inc {
            inc.sort_unstable();
            inc.dedup();
            if inc.len() < 2
                || self.sub_terminal_nodes.contains(&nid)
                || mapped_dc_nodes.contains(&nid)
            {
                continue;
            }
            let first = inc[0];
            for &other in &inc[1..] {
                dc_dsu.union(first, other);
            }
        }
        for (nid, mut inc) in crossing_ends {
            inc.sort_unstable();
            inc.dedup();
            if inc.len() == 2
                && !self.sub_terminal_nodes.contains(&nid)
                && !mapped_dc_nodes.contains(&nid)
            {
                dc_dsu.union(inc[0], inc[1]);
            }
        }

        let mut comps: HashMap<usize, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in dc_run_indices.iter().enumerate() {
            comps.entry(dc_dsu.find(local_i)).or_default().push(ridx);
        }

        let mut comp_list: Vec<Vec<usize>> = comps.into_values().collect();
        for rlist in &mut comp_list {
            rlist.sort_unstable_by_key(|&ri| {
                (
                    self.lines[self.runs[ri].line_idx].osm_id,
                    self.runs[ri].run_idx,
                )
            });
        }
        comp_list.sort_by_key(|rlist| {
            (
                self.lines[self.runs[rlist[0]].line_idx].osm_id,
                self.runs[rlist[0]].run_idx,
            )
        });

        for rlist in comp_list {
            let anchor_line_idx = self.runs[rlist[0]].line_idx;
            let anchor_way = self.lines[anchor_line_idx].osm_id;
            let anchor_run = self.runs[rlist[0]].run_idx;
            let cid = alloc_synthetic_id(&mut self.used_ids, 1, 'W', anchor_way, anchor_run as i64);

            let mut length_km = 0.0;
            let mut max_voltage: Option<i32> = None;
            let mut comp_voltages = Vec::new();
            let mut bbox: Option<[f64; 4]> = None;
            let mut lat_sum = 0.0;
            let mut lon_sum = 0.0;
            let mut way_ids_set = Vec::with_capacity(rlist.len());
            let mut way_runs_list = Vec::with_capacity(rlist.len());
            let mut touched_sub_indices = Vec::new();

            for &ridx in &rlist {
                self.runs[ridx].circuit_id = Some(cid);
                let li = self.runs[ridx].line_idx;
                let l = &self.lines[li];
                length_km += self.run_length_km(ridx);
                max_voltage = match (max_voltage, l.max_voltage) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                push_line_voltages(&mut comp_voltages, l);
                merge_bbox(&mut bbox, l.bbox);
                lat_sum += l.lat;
                lon_sum += l.lon;
                way_ids_set.push(l.osm_id);
                way_runs_list.push((li, self.runs[ridx].run_idx));

                if self.runs[ridx].is_start
                    && let Some(slist) = self.way_end_subs.get(&(li, true))
                {
                    touched_sub_indices.extend(slist.iter().copied());
                }
                if self.runs[ridx].is_end
                    && let Some(slist) = self.way_end_subs.get(&(li, false))
                {
                    touched_sub_indices.extend(slist.iter().copied());
                }
            }
            way_ids_set.sort_unstable();
            way_ids_set.dedup();
            touched_sub_indices.sort_unstable();
            touched_sub_indices.dedup();

            let mut sub_names = Vec::new();
            for sidx in &touched_sub_indices {
                let s = &self.substations[*sidx];
                if let Some(ref name) = s.name
                    && !name.is_empty()
                    && !sub_names.contains(name)
                {
                    sub_names.push(name.clone());
                }
                self.members.push(SolvedCircuitMember {
                    circuit_id: cid,
                    member_kind: 'S',
                    osm_type: s.osm_type,
                    osm_id: s.osm_id,
                    part_idx: -1,
                });
            }
            sub_names.sort();

            let lat = lat_sum / rlist.len() as f64;
            let lon = lon_sum / rlist.len() as f64;
            let anchor_is_split = (self.line_run_range[anchor_line_idx].1
                - self.line_run_range[anchor_line_idx].0)
                > 1;

            let cidx = self.circuits.len();
            self.circuits.push(SolvedCircuit {
                circuit_id: cid,
                kind: SolvedCircuitKind::SyntheticCircuit,
                mode_reason: None,
                non_bridging: false,
                non_bridging_reason: None,
                non_bridging_via_node_id: None,
                substation_osm_type: None,
                substation_osm_id: None,
                bus_index: None,
                bus_count: None,
                max_voltage,
                voltage_pretty: format_voltages_pretty(comp_voltages)
                    .or_else(|| max_voltage.map(format_voltage_pretty)),
                freq: LineFreq::Dc,
                frequency_raw: Some("0".to_owned()),
                is_dc: true,
                length_km: (length_km * 10.0).round() / 10.0,
                effective_km: 0.0,
                lat,
                lon,
                bbox: bbox.unwrap_or([lon, lat, lon, lat]),
                substation_names: sub_names,
                anchor_osm_id: anchor_way,
                anchor_is_split,
                way_ids: way_ids_set,
                way_runs: way_runs_list,
                anomalies: Vec::new(),
            });
            self.circuit_id_to_idx.insert(cid, cidx);
        }
    }

    /// Pass 4c: Synthesize unmapped non-bridging (`normally_open=yes` or
    /// `transmission_system=switchable`) bulk AC ways as
    /// `SyntheticCircuit { non_bridging: true, non_bridging_reason }`
    /// so they emit `OpenTie` boundary edges and appear under `Not connected` in
    /// Substation Connectivity just like mapped non-bridging circuits.
    fn synthesize_open_circuits(&mut self) {
        let open_line_indices: Vec<usize> = (0..self.lines.len())
            .filter(|&li| {
                let l = &self.lines[li];
                l.is_non_bridging()
                    && !l.is_dc
                    && l.in_substation.is_none()
                    && !matches!(l.freq, LineFreq::Traction | LineFreq::Mixed)
                    && l.max_voltage.is_some_and(|v| v >= CORE_MIN_VOLTAGE)
                    && self.line_all_mapped_circuits[li].is_empty()
            })
            .collect();
        if open_line_indices.is_empty() {
            return;
        }

        let mut dsu = Dsu::new(open_line_indices.len());
        let mut node_to_local: HashMap<i64, Vec<usize>> = HashMap::new();
        for (local_i, &li) in open_line_indices.iter().enumerate() {
            for &nid in &self.lines[li].nodes {
                if !self.crossing_nodes.contains(&nid) && !self.sub_terminal_nodes.contains(&nid) {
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
            let first = inc[0];
            for &other in &inc[1..] {
                dsu.union(first, other);
            }
        }

        let mut comps: HashMap<usize, Vec<usize>> = HashMap::new();
        for (local_i, &li) in open_line_indices.iter().enumerate() {
            comps.entry(dsu.find(local_i)).or_default().push(li);
        }
        let mut comp_list: Vec<Vec<usize>> = comps.into_values().collect();
        for llist in &mut comp_list {
            llist.sort_unstable_by_key(|&li| self.lines[li].osm_id);
        }
        comp_list.sort_by_key(|llist| self.lines[llist[0]].osm_id);

        for llist in comp_list {
            let anchor_way = self.lines[llist[0]].osm_id;
            let cid = alloc_synthetic_id(&mut self.used_ids, 4, 'W', anchor_way, 0);

            let mut length_km = 0.0;
            let mut max_voltage: Option<i32> = None;
            let mut comp_voltages = Vec::new();
            let mut bbox: Option<[f64; 4]> = None;
            let mut lat_sum = 0.0;
            let mut lon_sum = 0.0;
            let mut way_ids_set = Vec::with_capacity(llist.len());
            let mut freqs = Vec::with_capacity(llist.len());
            let mut freq_raw: Option<String> = None;
            let mut touched_sub_indices = Vec::new();

            for &li in &llist {
                let l = &self.lines[li];
                length_km += l.length_km;
                max_voltage = match (max_voltage, l.max_voltage) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                push_line_voltages(&mut comp_voltages, l);
                merge_bbox(&mut bbox, l.bbox);
                lat_sum += l.lat;
                lon_sum += l.lon;
                way_ids_set.push(l.osm_id);
                freqs.push(l.freq);
                if freq_raw.is_none() {
                    freq_raw = l.frequency_raw.clone();
                }
                self.line_open_ac[li].push(cid);
                self.members.push(SolvedCircuitMember {
                    circuit_id: cid,
                    member_kind: 'L',
                    osm_type: 'W',
                    osm_id: l.osm_id,
                    part_idx: -1,
                });
                if let Some(slist) = self.way_end_subs.get(&(li, true)) {
                    touched_sub_indices.extend(slist.iter().copied());
                }
                if let Some(slist) = self.way_end_subs.get(&(li, false)) {
                    touched_sub_indices.extend(slist.iter().copied());
                }
            }
            touched_sub_indices.sort_unstable();
            touched_sub_indices.dedup();

            let mut sub_names = Vec::new();
            for sidx in &touched_sub_indices {
                let s = &self.substations[*sidx];
                if let Some(ref name) = s.name
                    && !name.is_empty()
                    && !sub_names.contains(name)
                {
                    sub_names.push(name.clone());
                }
                self.members.push(SolvedCircuitMember {
                    circuit_id: cid,
                    member_kind: 'S',
                    osm_type: s.osm_type,
                    osm_id: s.osm_id,
                    part_idx: -1,
                });
            }
            sub_names.sort();

            let (eff_freq, _) = merge_freq(freqs);
            let any_switchable = llist.iter().any(|&li| self.lines[li].is_switchable);
            let lat = lat_sum / llist.len() as f64;
            let lon = lon_sum / llist.len() as f64;
            let cidx = self.circuits.len();
            self.circuits.push(SolvedCircuit {
                circuit_id: cid,
                kind: SolvedCircuitKind::SyntheticCircuit,
                mode_reason: None,
                non_bridging: true,
                non_bridging_reason: Some(if any_switchable {
                    NonBridgingReason::TaggedSwitchable
                } else {
                    NonBridgingReason::TaggedOpen
                }),
                non_bridging_via_node_id: None,
                substation_osm_type: None,
                substation_osm_id: None,
                bus_index: None,
                bus_count: None,
                max_voltage,
                voltage_pretty: format_voltages_pretty(comp_voltages)
                    .or_else(|| max_voltage.map(format_voltage_pretty)),
                freq: eff_freq,
                frequency_raw: freq_raw,
                is_dc: false,
                length_km: (length_km * 10.0).round() / 10.0,
                effective_km: 0.0,
                lat,
                lon,
                bbox: bbox.unwrap_or([lon, lat, lon, lat]),
                substation_names: sub_names,
                anchor_osm_id: anchor_way,
                anchor_is_split: false,
                way_ids: way_ids_set,
                way_runs: Vec::new(),
                anomalies: Vec::new(),
            });
            self.circuit_id_to_idx.insert(cid, cidx);
        }
    }

    fn detect_synthetic_node_anomaly(
        &self,
        nid: i64,
        inc: &[usize],
        ext_run_indices: &[usize],
    ) -> Option<CircuitAnomaly> {
        let mut inc_ways: Vec<i64> = inc
            .iter()
            .map(|&li| self.lines[self.runs[ext_run_indices[li]].line_idx].osm_id)
            .collect();
        inc_ways.sort_unstable();
        inc_ways.dedup();

        let mut degree = 0usize;
        let mut pass_throughs = 0usize;
        for &local_i in inc {
            let r = &self.runs[ext_run_indices[local_i]];
            let nodes = &self.lines[r.line_idx].nodes;
            for (pos, &node_val) in nodes[r.start..r.end].iter().enumerate() {
                if node_val == nid {
                    let abs_pos = r.start + pos;
                    if abs_pos == 0 || abs_pos + 1 == nodes.len() {
                        degree += 1;
                    } else {
                        degree += 2;
                        pass_throughs += 1;
                    }
                }
            }
        }

        let voltage_mismatch = has_voltage_mismatch(
            inc.iter()
                .map(|&li| &self.lines[self.runs[ext_run_indices[li]].line_idx]),
        );

        let mut operators: Vec<&str> = inc
            .iter()
            .filter_map(|&li| {
                self.lines[self.runs[ext_run_indices[li]].line_idx]
                    .operator
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .collect();
        operators.sort_unstable();
        operators.dedup();

        let kind = if degree >= 4 && pass_throughs >= 1 {
            AnomalyKind::UnmarkedCrossing
        } else if voltage_mismatch {
            AnomalyKind::VoltageMismatch
        } else if operators.len() >= 2 {
            AnomalyKind::OperatorMismatch
        } else {
            return None;
        };
        Some(CircuitAnomaly {
            node_id: nid,
            kind,
            incident_ways: inc_ways,
        })
    }

    fn circuits_at_way_end(&self, line_idx: usize, is_start: Option<bool>) -> Vec<i64> {
        if !self.line_active_mapped[line_idx].is_empty() {
            return self.line_active_mapped[line_idx].clone();
        }
        if !self.line_active_dc_mapped[line_idx].is_empty() {
            return self.line_active_dc_mapped[line_idx].clone();
        }
        if self.line_has_open_mapped[line_idx] {
            return Vec::new();
        }
        let (rs, re) = self.line_run_range[line_idx];
        let mut out = Vec::new();
        for r in &self.runs[rs..re] {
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
    }

    /// Like `circuits_at_way_end`, but when an unmapped AC way terminates inside an
    /// opaque converter yard (so its end node(s) were clipped by `OpaqueConverterYard`
    /// or `Converter`), falls back to the adjacent run reaching that converter boundary.
    fn circuits_at_converter_way_end(&self, line_idx: usize, is_start: Option<bool>) -> Vec<i64> {
        let direct = self.circuits_at_way_end(line_idx, is_start);
        if !direct.is_empty() || self.lines[line_idx].is_dc {
            return direct;
        }
        let (rs, re) = self.line_run_range[line_idx];
        if rs == re {
            return Vec::new();
        }
        let nodes = &self.lines[line_idx].nodes;
        let is_conv_barrier = |nid: &i64| {
            matches!(
                self.blocked_nodes.get(nid),
                Some(BarrierKind::OpaqueConverterYard | BarrierKind::Converter)
            )
        };
        let mut out = Vec::new();
        if matches!(is_start, Some(true) | None) {
            let first_run = &self.runs[rs];
            if first_run.start > 0
                && nodes[..first_run.start].iter().all(is_conv_barrier)
                && let Some(cid) = first_run.circuit_id
            {
                out.push(cid);
            }
        }
        if matches!(is_start, Some(false) | None) {
            let last_run = &self.runs[re - 1];
            if last_run.end < nodes.len()
                && nodes[last_run.end..].iter().all(is_conv_barrier)
                && let Some(cid) = last_run.circuit_id
            {
                out.push(cid);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Pass 5: Record orthogonal substation provenance (`SolvedSubstation`) and
    /// synthesize coarse substation buses (`synthetic_bus_coarse`) + endpoint edges.
    fn synthesize_coarse_substation_buses(&mut self) {
        for sub in self.substations {
            let mut incident_cids: Vec<i64> = Vec::new();
            let mut cid_to_end_nodes: HashMap<i64, Vec<i64>> = HashMap::new();
            for &(wid, is_start) in &sub.way_ends {
                if let Some(&li) = self.way_to_idx.get(&wid) {
                    let nodes = &self.lines[li].nodes;
                    let mut end_nids: Vec<i64> = Vec::with_capacity(2);
                    match is_start {
                        Some(true) => {
                            if let Some(&nid) = nodes.first() {
                                end_nids.push(nid);
                            }
                        }
                        Some(false) => {
                            if let Some(&nid) = nodes.last() {
                                end_nids.push(nid);
                            }
                        }
                        None => {
                            if let Some(&nid) = nodes.first() {
                                end_nids.push(nid);
                            }
                            if let Some(&nid) = nodes.last()
                                && !end_nids.contains(&nid)
                            {
                                end_nids.push(nid);
                            }
                        }
                    }
                    for cid in self.circuits_at_way_end(li, is_start) {
                        incident_cids.push(cid);
                        if !end_nids.is_empty() {
                            cid_to_end_nodes
                                .entry(cid)
                                .or_default()
                                .extend(end_nids.iter().copied());
                        }
                    }
                }
            }
            if sub.detail == SubstationDetail::Detailed
                && sub.role != SubstationRole::Transition
                && let Some(sub_runs) = self.fine_sub_runs.get(&(sub.osm_type, sub.osm_id))
            {
                for &ri in sub_runs {
                    if let Some(cid) = self.runs[ri].circuit_id {
                        incident_cids.push(cid);
                    }
                }
            }
            incident_cids.sort_unstable();
            incident_cids.dedup();

            // Transition stations are passive overhead↔cable pass-throughs for both
            // AC and DC — never spatially bus separate circuits together.
            if sub.role == SubstationRole::Transition {
                self.solved_substations.push(SolvedSubstation {
                    osm_type: sub.osm_type,
                    osm_id: sub.osm_id,
                    role: SubstationRole::Transition,
                    detail: sub.detail,
                    note: None,
                });
                continue;
            }

            // Coarse converter substations never form AC buses; their AC↔DC and
            // back-to-back AC↔AC boundary edges are emitted in Pass 7.
            if sub.role == SubstationRole::Converter && sub.detail == SubstationDetail::Coarse {
                self.solved_substations.push(SolvedSubstation {
                    osm_type: sub.osm_type,
                    osm_id: sub.osm_id,
                    role: SubstationRole::Converter,
                    detail: SubstationDetail::Coarse,
                    note: sub
                        .inferred_converter
                        .then_some(SubstationSolverNote::InferredConverter),
                });
                continue;
            }

            let mut ac_incident_cids: Vec<i64> = incident_cids
                .iter()
                .copied()
                .filter(|cid| {
                    self.circuit_id_to_idx
                        .get(cid)
                        .is_some_and(|&ci| self.circuits[ci].is_active_ac())
                })
                .collect();

            if sub.detail == SubstationDetail::Detailed {
                let note = match (sub.has_internal_wiring, sub.has_barriers) {
                    (true, true) => Some(SubstationSolverNote::InternalWiringWithBarriers),
                    (false, true) => Some(SubstationSolverNote::BarriersPresent),
                    (true, false) => Some(SubstationSolverNote::InternalWiring),
                    (false, false) => None,
                };
                self.solved_substations.push(SolvedSubstation {
                    osm_type: sub.osm_type,
                    osm_id: sub.osm_id,
                    role: sub.role,
                    detail: SubstationDetail::Detailed,
                    note,
                });
                if !ac_incident_cids.is_empty() {
                    self.substation_incident_circuits
                        .insert((sub.osm_type, sub.osm_id), ac_incident_cids);
                }
                continue;
            }

            // Standard · Coarse substation
            if ac_incident_cids.len() >= 2
                && has_freq_conflict_iter(
                    ac_incident_cids
                        .iter()
                        .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                        .map(|&ci| self.circuits[ci].freq),
                )
            {
                self.freq_blocked_subs += 1;
                self.solved_substations.push(SolvedSubstation {
                    osm_type: sub.osm_type,
                    osm_id: sub.osm_id,
                    role: SubstationRole::Standard,
                    detail: SubstationDetail::Coarse,
                    note: Some(SubstationSolverNote::FrequencyConflict),
                });
                if ac_incident_cids.len() <= 12 {
                    for i in 0..ac_incident_cids.len() {
                        for j in (i + 1)..ac_incident_cids.len() {
                            let fa =
                                self.circuits[self.circuit_id_to_idx[&ac_incident_cids[i]]].freq;
                            let fb =
                                self.circuits[self.circuit_id_to_idx[&ac_incident_cids[j]]].freq;
                            if fa.conflicts_with(fb) {
                                self.push_edge(
                                    ac_incident_cids[i],
                                    ac_incident_cids[j],
                                    CircuitLinkKind::FrequencyBarrier,
                                    Some(sub.osm_type),
                                    sub.osm_id,
                                    0,
                                );
                            }
                        }
                    }
                }
                continue;
            }

            self.solved_substations.push(SolvedSubstation {
                osm_type: sub.osm_type,
                osm_id: sub.osm_id,
                role: SubstationRole::Standard,
                detail: SubstationDetail::Coarse,
                note: None,
            });
            if ac_incident_cids.is_empty() {
                continue;
            }

            let bus_cid = alloc_synthetic_id(&mut self.used_ids, 3, sub.osm_type, sub.osm_id, 0);
            let (eff_freq, _) = merge_freq(
                ac_incident_cids
                    .iter()
                    .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                    .map(|&ci| self.circuits[ci].freq),
            );
            let max_voltage = sub.max_voltage.or_else(|| {
                ac_incident_cids
                    .iter()
                    .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                    .filter_map(|&ci| self.circuits[ci].max_voltage)
                    .max()
            });
            let voltage_pretty = sub
                .voltage_pretty
                .clone()
                .or_else(|| {
                    format_voltages_pretty(
                        ac_incident_cids
                            .iter()
                            .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                            .filter_map(|&ci| self.circuits[ci].max_voltage),
                    )
                })
                .or_else(|| max_voltage.map(format_voltage_pretty));

            let coarse_runs = self
                .fine_sub_runs
                .get(&(sub.osm_type, sub.osm_id))
                .cloned()
                .unwrap_or_default();
            let mut coarse_way_ids: Vec<i64> = Vec::new();
            let mut coarse_way_runs: Vec<(usize, usize)> = Vec::new();
            for &ridx in &coarse_runs {
                self.runs[ridx].circuit_id = Some(bus_cid);
                let r = &self.runs[ridx];
                let li = r.line_idx;
                let l = &self.lines[li];
                if !coarse_way_ids.contains(&l.osm_id) {
                    coarse_way_ids.push(l.osm_id);
                }
                let (rs, re) = self.line_run_range[li];
                let is_split = (re - rs) > 1;
                if is_split {
                    coarse_way_runs.push((li, r.run_idx));
                    self.members.push(SolvedCircuitMember {
                        circuit_id: bus_cid,
                        member_kind: 'L',
                        osm_type: 'W',
                        osm_id: l.osm_id,
                        part_idx: r.run_idx as i64,
                    });
                } else {
                    self.members.push(SolvedCircuitMember {
                        circuit_id: bus_cid,
                        member_kind: 'L',
                        osm_type: 'W',
                        osm_id: l.osm_id,
                        part_idx: -1,
                    });
                }
                for &nid in &l.nodes[r.start..r.end] {
                    if !self.crossing_nodes.contains(&nid) {
                        self.coarse_sub_terminal_buses
                            .entry(nid)
                            .or_default()
                            .push(bus_cid);
                    }
                }
            }

            let cidx = self.circuits.len();
            self.circuits.push(SolvedCircuit {
                circuit_id: bus_cid,
                kind: SolvedCircuitKind::SyntheticBusCoarse,
                mode_reason: Some(SubstationModeReason::NoInternalWiring),
                non_bridging: false,
                non_bridging_reason: None,
                non_bridging_via_node_id: None,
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
                effective_km: 0.0,
                lat: sub.lat,
                lon: sub.lon,
                bbox: sub.bbox,
                substation_names: sub.name.clone().into_iter().collect(),
                anchor_osm_id: sub.osm_id,
                anchor_is_split: false,
                way_ids: coarse_way_ids,
                way_runs: coarse_way_runs,
                anomalies: Vec::new(),
            });
            self.circuit_id_to_idx.insert(bus_cid, cidx);
            self.members.push(SolvedCircuitMember {
                circuit_id: bus_cid,
                member_kind: 'S',
                osm_type: sub.osm_type,
                osm_id: sub.osm_id,
                part_idx: -1,
            });

            for &other_cid in &ac_incident_cids {
                let mut end_nids = cid_to_end_nodes.remove(&other_cid).unwrap_or_default();
                end_nids.sort_unstable();
                end_nids.dedup();
                if end_nids.is_empty() {
                    self.push_edge(
                        bus_cid,
                        other_cid,
                        CircuitLinkKind::SubstationEndpoint,
                        Some(sub.osm_type),
                        sub.osm_id,
                        1,
                    );
                } else {
                    for nid in end_nids {
                        self.push_edge(
                            bus_cid,
                            other_cid,
                            CircuitLinkKind::SubstationEndpoint,
                            Some('N'),
                            nid,
                            1,
                        );
                    }
                }
            }
            let mut members_set: HashSet<i64> = ac_incident_cids.iter().copied().collect();
            members_set.insert(bus_cid);
            self.coarse_bus_members.insert(bus_cid, members_set);
            for &(wid, is_start) in &sub.way_ends {
                if let Some(&li) = self.way_to_idx.get(&wid) {
                    if self.lines[li].is_dc || self.lines[li].is_non_bridging() {
                        continue;
                    }
                    let nodes = &self.lines[li].nodes;
                    let push_end = |at_start: bool, map: &mut HashMap<i64, Vec<i64>>| {
                        let end_node = if at_start {
                            nodes.first()
                        } else {
                            nodes.last()
                        };
                        if let Some(&nid) = end_node {
                            map.entry(nid).or_default().push(bus_cid);
                        }
                    };
                    match is_start {
                        Some(true) => push_end(true, &mut self.coarse_sub_terminal_buses),
                        Some(false) => push_end(false, &mut self.coarse_sub_terminal_buses),
                        None => {
                            push_end(true, &mut self.coarse_sub_terminal_buses);
                            push_end(false, &mut self.coarse_sub_terminal_buses);
                        }
                    }
                }
            }
            ac_incident_cids.push(bus_cid);

            self.substation_incident_circuits
                .insert((sub.osm_type, sub.osm_id), ac_incident_cids);
        }
    }

    /// Pass 6: Emit weighted shared-node edges between distinct active AC circuits,
    /// and between distinct active DC circuits (never AC↔DC).
    fn emit_shared_node_edges(&mut self) {
        let mut ac_node_incidents: HashMap<i64, Vec<(i64, usize, bool)>> = HashMap::new();
        let mut dc_node_incidents: HashMap<i64, Vec<i64>> = HashMap::new();

        for (li, l) in self.lines.iter().enumerate() {
            if !self.line_active_mapped[li].is_empty() {
                let is_multi = self.line_is_multi_mapped[li];
                for &nid in &l.nodes {
                    if self.blocked_nodes.contains_key(&nid) || self.crossing_nodes.contains(&nid) {
                        continue;
                    }
                    let entry = ac_node_incidents.entry(nid).or_default();
                    for &cid in &self.line_active_mapped[li] {
                        entry.push((cid, li, is_multi));
                    }
                }
            } else if !self.line_active_dc_mapped[li].is_empty() {
                for &nid in &l.nodes {
                    let is_dc_blocked = self
                        .blocked_nodes
                        .get(&nid)
                        .is_some_and(|bk| !matches!(bk, BarrierKind::OpaqueConverterYard));
                    if is_dc_blocked || self.crossing_nodes.contains(&nid) {
                        continue;
                    }
                    let entry = dc_node_incidents.entry(nid).or_default();
                    for &cid in &self.line_active_dc_mapped[li] {
                        entry.push(cid);
                    }
                }
            } else {
                let (rs, re) = self.line_run_range[li];
                for r in &self.runs[rs..re] {
                    let Some(cid) = r.circuit_id else {
                        continue;
                    };
                    if l.is_dc {
                        for &nid in &l.nodes[r.start..r.end] {
                            if !self.crossing_nodes.contains(&nid) {
                                dc_node_incidents.entry(nid).or_default().push(cid);
                            }
                        }
                    } else {
                        for &nid in &l.nodes[r.start..r.end] {
                            if !self.crossing_nodes.contains(&nid) {
                                ac_node_incidents
                                    .entry(nid)
                                    .or_default()
                                    .push((cid, li, false));
                            }
                        }
                    }
                }
            }
        }

        let mut node_list: Vec<_> = ac_node_incidents.into_iter().collect();
        node_list.sort_unstable_by_key(|(nid, _)| *nid);

        for (nid, mut inc) in node_list {
            inc.sort_unstable();
            inc.dedup();

            let mut distinct_cids: Vec<i64> = inc.iter().map(|&(cid, _, _)| cid).collect();
            distinct_cids.sort_unstable();
            distinct_cids.dedup();
            if distinct_cids.len() < 2 {
                continue;
            }

            if inc.iter().any(|&(_, _, m)| m) {
                let first_line = inc[0].1;
                let has_multiple_ways = inc[1..].iter().any(|&(_, li, _)| li != first_line);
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
                let multi_passes_through = self.multi_interior_nodes.contains(&nid);

                if !has_multiple_ways || circuit_routes_here || multi_passes_through {
                    if circuit_routes_here || (has_multiple_ways && multi_passes_through) {
                        self.circuit_partitioned_nodes += 1;
                    }
                    continue;
                }
            }

            // Suppress redundant higher-weight SharedNode bypass across a coarse substation.
            if let Some(bus_ids) = self.coarse_sub_terminal_buses.get(&nid)
                && bus_ids.iter().any(|bid| {
                    self.coarse_bus_members
                        .get(bid)
                        .is_some_and(|set| distinct_cids.iter().all(|cid| set.contains(cid)))
                })
            {
                continue;
            }

            if has_freq_conflict_iter(
                distinct_cids
                    .iter()
                    .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                    .map(|&ci| self.circuits[ci].freq),
            ) {
                self.freq_blocked_nodes += 1;
                if distinct_cids.len() <= 12 {
                    for i in 0..distinct_cids.len() {
                        for j in (i + 1)..distinct_cids.len() {
                            let fa = self.circuits[self.circuit_id_to_idx[&distinct_cids[i]]].freq;
                            let fb = self.circuits[self.circuit_id_to_idx[&distinct_cids[j]]].freq;
                            if fa.conflicts_with(fb) {
                                self.push_edge(
                                    distinct_cids[i],
                                    distinct_cids[j],
                                    CircuitLinkKind::FrequencyBarrier,
                                    Some('N'),
                                    nid,
                                    0,
                                );
                            }
                        }
                    }
                }
                continue;
            }

            let (link_kind, weight) = self.classify_shared_node_edge(nid, &inc, &distinct_cids);
            let hub = distinct_cids[0];
            for &other in &distinct_cids[1..] {
                self.push_edge(hub, other, link_kind, Some('N'), nid, weight);
            }
        }

        // DC-to-DC shared nodes (never mix with AC).
        let mut dc_node_list: Vec<_> = dc_node_incidents.into_iter().collect();
        dc_node_list.sort_unstable_by_key(|(nid, _)| *nid);
        for (nid, mut cids) in dc_node_list {
            cids.sort_unstable();
            cids.dedup();
            if cids.len() < 2 {
                continue;
            }
            let hub = cids[0];
            for &other in &cids[1..] {
                self.push_edge(hub, other, CircuitLinkKind::SharedNode, Some('N'), nid, 5);
            }
        }
    }

    /// Pass 7: Emit non-synchronous boundary edges (`dc_converter` and `tie`)
    /// across converter nodes, converter substations, open switches, and
    /// normally-open AC tie circuits so Stage 2 can resolve intra-grid DC and
    /// mark true interties while keeping AC grids strictly isolated.
    fn emit_converter_and_tie_edges(&mut self) {
        // Map every node touched by an active AC/DC circuit or open AC mapped circuit.
        let mut node_ac: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut node_dc: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut node_open_ac: HashMap<i64, Vec<i64>> = HashMap::new();

        for (li, l) in self.lines.iter().enumerate() {
            if !self.line_active_mapped[li].is_empty() {
                for &nid in &l.nodes {
                    if self.crossing_nodes.contains(&nid) {
                        continue;
                    }
                    node_ac
                        .entry(nid)
                        .or_default()
                        .extend(self.line_active_mapped[li].iter().copied());
                }
            } else if !self.line_active_dc_mapped[li].is_empty() {
                for &nid in &l.nodes {
                    if self.crossing_nodes.contains(&nid) {
                        continue;
                    }
                    node_dc
                        .entry(nid)
                        .or_default()
                        .extend(self.line_active_dc_mapped[li].iter().copied());
                }
            } else if !self.line_open_ac[li].is_empty() {
                for &nid in &l.nodes {
                    if self.crossing_nodes.contains(&nid) {
                        continue;
                    }
                    node_open_ac
                        .entry(nid)
                        .or_default()
                        .extend(self.line_open_ac[li].iter().copied());
                }
            } else {
                // For unmapped ways split at a barrier node `pos`, the adjacent runs
                // `[..pos)` and `[pos+1..)` both terminate at `nodes[pos]`.
                let (rs, re) = self.line_run_range[li];
                for r in &self.runs[rs..re] {
                    let Some(cid) = r.circuit_id else {
                        continue;
                    };
                    let target = if l.is_dc { &mut node_dc } else { &mut node_ac };
                    for &nid in &l.nodes[r.start..r.end] {
                        if !self.crossing_nodes.contains(&nid) {
                            target.entry(nid).or_default().push(cid);
                        }
                    }
                    if r.start > 0
                        && let Some(&bnid) = l.nodes.get(r.start - 1)
                        && self.blocked_nodes.contains_key(&bnid)
                    {
                        target.entry(bnid).or_default().push(cid);
                    }
                    if r.end < l.nodes.len()
                        && let Some(&bnid) = l.nodes.get(r.end)
                        && self.blocked_nodes.contains_key(&bnid)
                    {
                        target.entry(bnid).or_default().push(cid);
                    }
                }
            }
        }

        // 1. Explicit barrier nodes (`power=converter`, open `switch`, `jumper=no`).
        let mut barrier_nodes: Vec<(i64, BarrierKind)> = self
            .blocked_nodes
            .iter()
            .filter(|(_, bk)| !matches!(bk, BarrierKind::OpaqueConverterYard))
            .map(|(&nid, &bk)| (nid, bk))
            .collect();
        barrier_nodes.sort_unstable_by_key(|(nid, _)| *nid);

        for (nid, bkind) in barrier_nodes {
            let mut ac = node_ac.get(&nid).cloned().unwrap_or_default();
            ac.sort_unstable();
            ac.dedup();
            let mut dc = node_dc.get(&nid).cloned().unwrap_or_default();
            dc.sort_unstable();
            dc.dedup();

            match bkind {
                BarrierKind::Converter => {
                    if !dc.is_empty() && !ac.is_empty() {
                        for &d_cid in &dc {
                            for &a_cid in &ac {
                                self.push_edge(
                                    d_cid,
                                    a_cid,
                                    CircuitLinkKind::DcConverter,
                                    Some('N'),
                                    nid,
                                    0,
                                );
                            }
                        }
                    } else if dc.is_empty() && ac.len() >= 2 && ac.len() <= 12 {
                        // Back-to-back HVDC converter or VFT node between AC circuits/buses.
                        for i in 0..ac.len() {
                            for j in (i + 1)..ac.len() {
                                self.push_edge(
                                    ac[i],
                                    ac[j],
                                    CircuitLinkKind::AsyncTie,
                                    Some('N'),
                                    nid,
                                    0,
                                );
                            }
                        }
                    }
                }
                BarrierKind::Switch | BarrierKind::JumperNo => {
                    if ac.len() >= 2 && ac.len() <= 8 {
                        for i in 0..ac.len() {
                            for j in (i + 1)..ac.len() {
                                self.push_edge(
                                    ac[i],
                                    ac[j],
                                    CircuitLinkKind::OpenTie,
                                    Some('N'),
                                    nid,
                                    0,
                                );
                            }
                        }
                    }
                }
                BarrierKind::OpaqueConverterYard => {}
            }
        }

        // 2. Converter substations (`SubstationRole::Converter`): link touching DC
        //    circuits to touching AC circuits/buses (`dc_converter`), or emit `async_tie`
        //    edges across coarse back-to-back converter stations with no DC lines.
        for sub in self.substations {
            if sub.role != SubstationRole::Converter {
                continue;
            }
            let is_coarse = sub.detail == SubstationDetail::Coarse;
            let mut ac = Vec::new();
            let mut dc = Vec::new();
            for &(wid, is_start) in &sub.way_ends {
                if let Some(&li) = self.way_to_idx.get(&wid) {
                    for cid in self.circuits_at_converter_way_end(li, is_start) {
                        if let Some(&ci) = self.circuit_id_to_idx.get(&cid) {
                            let c = &self.circuits[ci];
                            if c.is_dc && !c.non_bridging {
                                dc.push(cid);
                            } else if c.is_active_ac() {
                                ac.push(cid);
                            }
                        }
                    }
                }
            }
            if let Some(sub_runs) = self.fine_sub_runs.get(&(sub.osm_type, sub.osm_id)) {
                for &ri in sub_runs {
                    if let Some(cid) = self.runs[ri].circuit_id {
                        ac.push(cid);
                    }
                }
            }
            ac.sort_unstable();
            ac.dedup();
            dc.sort_unstable();
            dc.dedup();

            if !dc.is_empty() && !ac.is_empty() {
                for &d_cid in &dc {
                    for &a_cid in &ac {
                        self.push_edge(
                            d_cid,
                            a_cid,
                            CircuitLinkKind::DcConverter,
                            Some(sub.osm_type),
                            sub.osm_id,
                            0,
                        );
                    }
                }
            } else if is_coarse && dc.is_empty() && ac.len() >= 2 && ac.len() <= 12 {
                for i in 0..ac.len() {
                    for j in (i + 1)..ac.len() {
                        self.push_edge(
                            ac[i],
                            ac[j],
                            CircuitLinkKind::AsyncTie,
                            Some(sub.osm_type),
                            sub.osm_id,
                            0,
                        );
                    }
                }
            }
        }

        // 3. Normally-open AC circuits (mapped OR synthetic) touching active AC
        //    circuits/buses: emit `open_tie` edges so open AC ties are visible.
        let mut open_nodes: Vec<(i64, Vec<i64>)> = node_open_ac.into_iter().collect();
        open_nodes.sort_unstable_by_key(|(nid, _)| *nid);
        for (nid, mut open_cids) in open_nodes {
            let Some(ac_list) = node_ac.get(&nid) else {
                continue;
            };
            open_cids.sort_unstable();
            open_cids.dedup();
            let mut ac = ac_list.clone();
            ac.sort_unstable();
            ac.dedup();
            for &open_cid in &open_cids {
                for &a_cid in &ac {
                    self.push_edge(open_cid, a_cid, CircuitLinkKind::OpenTie, Some('N'), nid, 0);
                }
            }
        }

        // 4. Normally-open internal substation bay/jumper ways directly bridging
        //    two distinct active AC buses/circuits: emit direct `open_tie` edge.
        for l in self.lines {
            if !l.is_non_bridging() || l.is_dc || l.in_substation.is_none() {
                continue;
            }
            let mut touched = Vec::new();
            for &nid in &l.nodes {
                if let Some(ac_list) = node_ac.get(&nid) {
                    touched.extend(ac_list.iter().copied());
                }
            }
            touched.sort_unstable();
            touched.dedup();
            if touched.len() >= 2 && touched.len() <= 8 {
                for i in 0..touched.len() {
                    for j in (i + 1)..touched.len() {
                        self.push_edge(
                            touched[i],
                            touched[j],
                            CircuitLinkKind::OpenTie,
                            Some('W'),
                            l.osm_id,
                            0,
                        );
                    }
                }
            }
        }
    }

    fn classify_shared_node_edge(
        &self,
        nid: i64,
        inc: &[(i64, usize, bool)],
        distinct_cids: &[i64],
    ) -> (CircuitLinkKind, u32) {
        let mut inc_lines: Vec<usize> = inc.iter().map(|&(_, li, _)| li).collect();
        inc_lines.sort_unstable();
        inc_lines.dedup();

        let mut degree = 0usize;
        let mut pass_throughs = 0usize;
        for &li in &inc_lines {
            let nodes = &self.lines[li].nodes;
            for (pos, &v) in nodes.iter().enumerate() {
                if v == nid {
                    if pos == 0 || pos + 1 == nodes.len() {
                        degree += 1;
                    } else {
                        degree += 2;
                        pass_throughs += 1;
                    }
                }
            }
        }

        let touches_bus = distinct_cids.iter().any(|cid| {
            self.circuit_id_to_idx
                .get(cid)
                .is_some_and(|&ci| self.circuits[ci].kind.is_substation_bus())
        });

        let voltage_mismatch = has_voltage_mismatch(inc_lines.iter().map(|&li| &self.lines[li]));

        let all_high_conf = distinct_cids.iter().all(|cid| {
            self.circuit_id_to_idx.get(cid).is_some_and(|&ci| {
                matches!(
                    self.circuits[ci].kind,
                    SolvedCircuitKind::MappedCircuit | SolvedCircuitKind::SyntheticBusFine
                )
            })
        });

        if !touches_bus && degree >= 4 && pass_throughs >= 1 {
            (CircuitLinkKind::UnmarkedCrossing, 1)
        } else if !touches_bus && voltage_mismatch {
            (CircuitLinkKind::VoltageMismatch, 1)
        } else if all_high_conf {
            (CircuitLinkKind::SharedNode, 20)
        } else {
            (CircuitLinkKind::SharedNode, 5)
        }
    }

    /// Compute shared-pylon de-duplicated route length (`effective_km`) for every
    /// active AC and active DC circuit so full and fast Stage 2 share one stats
    /// accumulator without double-counting multi-circuit ways or bipolar DC poles.
    fn compute_effective_km(&mut self) {
        let mut mapped_ac_count: HashMap<i64, u32> = HashMap::new();
        let mut mapped_dc_count: HashMap<i64, u32> = HashMap::new();

        for c in &self.circuits {
            if c.kind != SolvedCircuitKind::MappedCircuit {
                continue;
            }
            if c.is_active_ac() {
                for &wid in &c.way_ids {
                    *mapped_ac_count.entry(wid).or_insert(0) += 1;
                }
            } else if c.is_dc && !c.non_bridging {
                for &wid in &c.way_ids {
                    *mapped_dc_count.entry(wid).or_insert(0) += 1;
                }
            }
        }

        let lines = self.lines;
        let runs = &self.runs;
        let line_run_range = &self.line_run_range;
        let way_to_idx = &self.way_to_idx;

        for c in &mut self.circuits {
            let counts = if c.is_active_ac() {
                &mapped_ac_count
            } else if c.is_dc && !c.non_bridging {
                &mapped_dc_count
            } else {
                c.effective_km = 0.0;
                continue;
            };

            let eff = if !c.way_runs.is_empty() {
                // Disjoint unmapped way runs never overlap across circuits; each run
                // contributes its vertex-weighted fractional slice of `length_km`.
                c.way_runs
                    .iter()
                    .map(|&(li, run_idx)| {
                        let (rs, re) = line_run_range[li];
                        let l = &lines[li];
                        if re - rs <= 1 {
                            return l.length_km;
                        }
                        let ridx = rs + run_idx;
                        let total_segs = l.nodes.len().saturating_sub(1);
                        if ridx < runs.len() && total_segs > 0 {
                            let run_segs =
                                runs[ridx].geom_end.saturating_sub(runs[ridx].geom_start);
                            l.length_km * (run_segs as f64 / total_segs as f64)
                        } else {
                            l.length_km / (re - rs).max(1) as f64
                        }
                    })
                    .sum()
            } else if !c.way_ids.is_empty() {
                c.way_ids
                    .iter()
                    .filter_map(|wid| way_to_idx.get(wid).map(|&li| (wid, li)))
                    .map(|(wid, li)| {
                        let mult = f64::from((*counts.get(wid).unwrap_or(&1)).max(1));
                        lines[li].length_km / mult
                    })
                    .sum()
            } else {
                0.0
            };
            c.effective_km = (eff * 1000.0).round() / 1000.0;
        }
    }

    fn finish(mut self) -> CircuitSolveOutput {
        self.compute_effective_km();

        let n = self.lines.len();
        let mut line_circuits: Vec<Vec<i64>> = vec![Vec::new(); n];
        for (idx, line_slot) in line_circuits.iter_mut().enumerate() {
            if !self.line_all_mapped_circuits[idx].is_empty() {
                *line_slot = std::mem::take(&mut self.line_all_mapped_circuits[idx]);
                continue;
            }
            if !self.line_open_ac[idx].is_empty() {
                *line_slot = std::mem::take(&mut self.line_open_ac[idx]);
                continue;
            }
            let (rs, re) = self.line_run_range[idx];
            if rs == re {
                continue;
            }
            let mut cids: Vec<i64> = self.runs[rs..re]
                .iter()
                .filter_map(|r| r.circuit_id)
                .collect();
            cids.sort_unstable();
            cids.dedup();
            if re - rs == 1 || cids.len() <= 1 {
                for &cid in &cids {
                    self.members.push(SolvedCircuitMember {
                        circuit_id: cid,
                        member_kind: 'L',
                        osm_type: 'W',
                        osm_id: self.lines[idx].osm_id,
                        part_idx: -1,
                    });
                }
                *line_slot = cids;
            }
        }

        let run_circuits = self.runs.iter().map(|r| r.circuit_id).collect();
        CircuitSolveOutput {
            circuits: self.circuits,
            members: self.members,
            edges: self.edges,
            substations: self.solved_substations,
            line_runs: self.line_runs,
            line_run_range: self.line_run_range,
            run_circuits,
            line_circuits,
            substation_incident_circuits: self.substation_incident_circuits,
            freq_blocked_nodes: self.freq_blocked_nodes,
            freq_blocked_subs: self.freq_blocked_subs,
            multi_circuit_ways: self.multi_circuit_ways,
            open_circuit_ways: self.open_circuit_ways,
            circuit_partitioned_nodes: self.circuit_partitioned_nodes,
        }
    }
}

/// Core pure-Rust Stage 1 electrical connectivity solver.
///
/// Takes raw OSM lines, substations, barriers, crossings, and mapped circuit
/// relations, and produces atomic `SolvedCircuit`s (mapped circuits, synthetic
/// inter-substation circuits, fine substation buses, coarse substation buses),
/// orthogonal `SolvedSubstation` provenance, and conducting/boundary
/// `SolvedCircuitEdge`s.
pub fn solve_circuits(
    lines: &[LineInput],
    blocked_nodes: &HashMap<i64, BarrierKind>,
    crossing_nodes: &HashSet<i64>,
    substations: &[SubstationInput],
    mapped_circuits: &[MappedCircuitInput],
) -> CircuitSolveOutput {
    let mut ctx = Stage1Ctx::new(
        lines,
        blocked_nodes,
        crossing_nodes,
        substations,
        mapped_circuits.len(),
    );
    ctx.resolve_mapped_circuits(mapped_circuits);
    ctx.split_unmapped_ways();
    ctx.synthesize_fine_substation_buses();
    ctx.synthesize_inter_substation_circuits();
    ctx.synthesize_dc_circuits();
    ctx.synthesize_open_circuits();
    ctx.synthesize_coarse_substation_buses();
    ctx.emit_shared_node_edges();
    ctx.emit_converter_and_tie_edges();
    ctx.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_line(osm_id: i64, max_voltage: Option<i32>, nodes: &[i64]) -> LineInput {
        LineInput {
            osm_id,
            voltages: max_voltage.into_iter().collect(),
            max_voltage,
            voltage_pretty: max_voltage.map(format_voltage_pretty),
            freq: LineFreq::Hz60,
            frequency_raw: Some("60".to_owned()),
            is_dc: false,
            normally_open: false,
            is_switchable: false,
            line_subtype: None,
            operator: None,
            length_km: 15.0,
            lat: 30.65,
            lon: -97.70,
            bbox: [-97.8, 30.6, -97.6, 30.7],
            nodes: nodes.to_vec(),
            in_substation: None,
            sub_spans: Vec::new(),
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
    fn mapped_circuit_interior_barrier_marks_whole_circuit_open_while_endpoint_barrier_keeps_it_closed()
     {
        let lines = vec![
            make_line(10, Some(345_000), &[1, 900, 2]),
            make_line(20, Some(345_000), &[10, 11]),
            make_line(21, Some(345_000), &[11, 901]),
            make_line(22, Some(345_000), &[901, 12]),
        ];
        let blocked = HashMap::from([(900, BarrierKind::Switch), (901, BarrierKind::Switch)]);
        let mapped = vec![
            MappedCircuitInput {
                osm_id: 1001,
                rel_kind: MappedRelationKind::Circuit,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(345_000),
                voltage_pretty: Some("345 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![10],
                substation_refs: vec![],
                substation_names: vec![],
            },
            MappedCircuitInput {
                osm_id: 1002,
                rel_kind: MappedRelationKind::Circuit,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(345_000),
                voltage_pretty: Some("345 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![20, 21],
                substation_refs: vec![],
                substation_names: vec![],
            },
        ];

        let out = solve_circuits(&lines, &blocked, &HashSet::new(), &[], &mapped);
        let c1001 = out.circuits.iter().find(|c| c.circuit_id == 1001).unwrap();
        assert!(c1001.non_bridging);
        assert_eq!(
            c1001.non_bridging_reason,
            Some(NonBridgingReason::InteriorSwitch)
        );
        assert!(!c1001.is_active_ac());

        let c1002 = out.circuits.iter().find(|c| c.circuit_id == 1002).unwrap();
        assert!(!c1002.non_bridging);
        assert_eq!(c1002.non_bridging_reason, None);
        assert!(c1002.is_active_ac());
        assert!(
            out.edges.iter().all(|e| !e.link_kind.is_conducting()),
            "endpoint switch must block conducting AC edges"
        );
        assert!(
            out.edges
                .iter()
                .any(|e| e.link_kind == CircuitLinkKind::OpenTie && e.via_osm_id == 901),
            "open switch 901 should emit a non-conducting OpenTie edge"
        );
    }

    #[test]
    fn fine_substation_splits_busbar_at_open_breaker_into_two_buses_and_coarse_substation_bridges()
    {
        let mut busbar = make_line(100, None, &[10, 11, 900, 12, 13]);
        busbar.line_subtype = Some("busbar".to_owned());
        busbar.in_substation = Some(('W', 5000));

        let lines = vec![
            busbar,
            make_line(101, Some(138_000), &[1, 10]),
            make_line(102, Some(138_000), &[13, 2]),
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
                role: SubstationRole::Standard,
                detail: SubstationDetail::Detailed,
                has_internal_wiring: true,
                has_barriers: true,
                inferred_converter: false,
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
                role: SubstationRole::Standard,
                detail: SubstationDetail::Coarse,
                has_internal_wiring: false,
                has_barriers: false,
                inferred_converter: false,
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
        let mut coarse_vias: Vec<(Option<char>, i64)> = coarse_edges
            .iter()
            .map(|e| (e.via_osm_type, e.via_osm_id))
            .collect();
        coarse_vias.sort_unstable();
        assert_eq!(coarse_vias, vec![(Some('N'), 21), (Some('N'), 22)]);
    }

    #[test]
    fn coarse_substation_suppresses_redundant_shared_node_bypass_edge() {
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
            role: SubstationRole::Standard,
            detail: SubstationDetail::Coarse,
            has_internal_wiring: false,
            has_barriers: false,
            inferred_converter: false,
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
    fn covered_internal_way_inside_coarse_substation_is_absorbed_without_spurious_crossing() {
        // External 345 kV line starts at node 10 inside coarse substation W5179, passes through
        // interior node 20 (still inside W5179) where a completely-covered internal U-loop way
        // crosses it, then exits east to node 30. External 230 kV line terminates at node 10.
        let mut internal_loop = make_line(1393, Some(345_000), &[11, 20, 12]);
        internal_loop.in_substation = Some(('W', 5179));
        let ext_345 = make_line(6110, Some(345_000), &[10, 20, 30]);
        let ext_230 = make_line(5179, Some(230_000), &[40, 10]);

        let subs = vec![SubstationInput {
            osm_type: 'W',
            osm_id: 5179,
            name: Some("Transformer Yard".to_owned()),
            max_voltage: Some(345_000),
            voltage_pretty: Some("345 kV; 230 kV".to_owned()),
            lat: 45.66,
            lon: -122.655,
            bbox: [-122.656, 45.659, -122.655, 45.660],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Coarse,
            has_internal_wiring: false,
            has_barriers: false,
            inferred_converter: false,
            way_ends: vec![
                (6110, Some(true)),
                (5179, Some(false)),
                (1393, Some(true)),
                (1393, Some(false)),
            ],
        }];

        let out = solve_circuits(
            &[internal_loop, ext_345, ext_230],
            &HashMap::new(),
            &HashSet::new(),
            &subs,
            &[],
        );

        let ext_links: Vec<&SolvedCircuit> = out
            .circuits
            .iter()
            .filter(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
            .collect();
        assert_eq!(ext_links.len(), 2);
        assert!(
            ext_links.iter().all(|c| c.anomalies.is_empty()),
            "expected no spurious crossing anomaly inside coarse substation, got {:?}",
            ext_links
                .iter()
                .map(|c| (&c.way_ids, &c.anomalies))
                .collect::<Vec<_>>()
        );
        assert!(
            ext_links.iter().all(|c| !c.way_ids.contains(&1393)),
            "covered internal way 1393 must not leak into external synthetic links"
        );

        let coarse = out
            .circuits
            .iter()
            .find(|c| c.kind == SolvedCircuitKind::SyntheticBusCoarse)
            .expect("expected coarse bus");
        assert_eq!(coarse.way_ids, vec![1393]);
        assert!(
            out.edges
                .iter()
                .all(|e| e.link_kind == CircuitLinkKind::SubstationEndpoint),
            "expected only SubstationEndpoint edges, got {:?}",
            out.edges
        );
        assert_eq!(out.edges.len(), 2);
    }

    #[test]
    fn synthetic_circuit_merges_t_taps_and_records_unmarked_4way_crossing_anomaly() {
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

    #[test]
    fn fine_bus_and_synthetic_circuit_report_all_distinct_voltages_descending() {
        let mut bus_345 = make_line(100, Some(345_000), &[10, 11]);
        bus_345.line_subtype = Some("busbar".to_owned());
        bus_345.in_substation = Some(('R', 9001));

        let mut bay_multi = make_line(101, Some(230_000), &[11, 12]);
        bay_multi.voltages = vec![230_000, 115_000];
        bay_multi.line_subtype = Some("bay".to_owned());
        bay_multi.in_substation = Some(('R', 9001));

        let mut ext_a = make_line(201, Some(230_000), &[20, 21]);
        ext_a.voltages = vec![230_000];
        let mut ext_b = make_line(202, Some(115_000), &[21, 22]);
        ext_b.voltages = vec![115_000];

        let subs = vec![SubstationInput {
            osm_type: 'R',
            osm_id: 9001,
            name: Some("Multi-Voltage Sub".to_owned()),
            max_voltage: Some(345_000),
            voltage_pretty: Some("345 kV; 230 kV; 115 kV".to_owned()),
            lat: 47.92,
            lon: -122.10,
            bbox: [-122.11, 47.91, -122.09, 47.93],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Detailed,
            has_internal_wiring: true,
            has_barriers: false,
            inferred_converter: false,
            way_ends: vec![],
        }];

        let out = solve_circuits(
            &[bus_345, bay_multi, ext_a, ext_b],
            &HashMap::new(),
            &HashSet::new(),
            &subs,
            &[],
        );

        let bus = out
            .circuits
            .iter()
            .find(|c| c.kind == SolvedCircuitKind::SyntheticBusFine)
            .expect("expected 1 fine bus");
        assert_eq!(bus.max_voltage, Some(345_000));
        assert_eq!(
            bus.voltage_pretty.as_deref(),
            Some("345 kV; 230 kV; 115 kV")
        );

        let ext = out
            .circuits
            .iter()
            .find(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
            .expect("expected 1 synthetic circuit");
        assert_eq!(ext.max_voltage, Some(230_000));
        assert_eq!(ext.voltage_pretty.as_deref(), Some("230 kV; 115 kV"));
    }

    #[test]
    fn emits_substation_provenance_frequency_barriers_open_synthetic_circuits_and_no_dc_transition_bridging()
     {
        let mut l50 = make_line(1, Some(500_000), &[10, 11]);
        l50.freq = LineFreq::Hz50;
        l50.frequency_raw = Some("50".to_owned());

        let mut l60 = make_line(2, Some(500_000), &[11, 12]);
        l60.freq = LineFreq::Hz60;
        l60.frequency_raw = Some("60".to_owned());

        // Unmapped normally_open=yes bulk AC line touching l60 at node 12 and l60_b at node 13
        let mut open_tie = make_line(3, Some(500_000), &[12, 13]);
        open_tie.normally_open = true;

        let l60_b = make_line(4, Some(500_000), &[13, 14]);

        // Two disconnected unmapped DC ways touching a Transition station -> must NOT spatially bridge
        let mut dc_a = make_line(5, Some(500_000), &[100, 101]);
        dc_a.is_dc = true;
        dc_a.freq = LineFreq::Dc;
        let mut dc_b = make_line(6, Some(500_000), &[102, 103]);
        dc_b.is_dc = true;
        dc_b.freq = LineFreq::Dc;

        let subs = vec![
            SubstationInput {
                osm_type: 'W',
                osm_id: 7001,
                name: Some("50/60 Border".to_owned()),
                max_voltage: Some(500_000),
                voltage_pretty: Some("500 kV".to_owned()),
                lat: 35.0,
                lon: 138.0,
                bbox: [137.9, 34.9, 138.1, 35.1],
                role: SubstationRole::Standard,
                detail: SubstationDetail::Coarse,
                has_internal_wiring: false,
                has_barriers: false,
                inferred_converter: false,
                way_ends: vec![(1, Some(false)), (2, Some(true))],
            },
            SubstationInput {
                osm_type: 'W',
                osm_id: 7002,
                name: Some("Cable Transition".to_owned()),
                max_voltage: Some(500_000),
                voltage_pretty: Some("500 kV".to_owned()),
                lat: 45.0,
                lon: -72.0,
                bbox: [-72.1, 44.9, -71.9, 45.1],
                role: SubstationRole::Transition,
                detail: SubstationDetail::Coarse,
                has_internal_wiring: false,
                has_barriers: false,
                inferred_converter: false,
                way_ends: vec![(5, Some(false)), (6, Some(true))],
            },
        ];

        let out = solve_circuits(
            &[l50, l60, open_tie, l60_b, dc_a, dc_b],
            &HashMap::new(),
            &HashSet::new(),
            &subs,
            &[],
        );

        // Substation provenance emitted for both 0-bus substations
        let s7001 = out
            .substations
            .iter()
            .find(|s| s.osm_id == 7001)
            .expect("expected SolvedSubstation for 50/60 border");
        assert_eq!(s7001.role, SubstationRole::Standard);
        assert_eq!(s7001.detail, SubstationDetail::Coarse);
        assert_eq!(s7001.note, Some(SubstationSolverNote::FrequencyConflict));

        let s7002 = out
            .substations
            .iter()
            .find(|s| s.osm_id == 7002)
            .expect("expected SolvedSubstation for transition");
        assert_eq!(s7002.role, SubstationRole::Transition);
        assert_eq!(s7002.detail, SubstationDetail::Coarse);
        assert_eq!(s7002.note, None);

        // FrequencyBarrier emitted on both the coarse sub and the shared node 11
        assert!(
            out.edges
                .iter()
                .any(|e| e.link_kind == CircuitLinkKind::FrequencyBarrier && e.via_osm_id == 7001),
            "coarse 50/60 Hz substation must emit FrequencyBarrier edge"
        );
        assert!(
            out.edges
                .iter()
                .any(|e| e.link_kind == CircuitLinkKind::FrequencyBarrier && e.via_osm_id == 11),
            "shared 50/60 Hz node must emit FrequencyBarrier edge"
        );

        // Unmapped normally_open way 3 becomes an open synthetic circuit with OpenTie edges
        let open_c = out
            .circuits
            .iter()
            .find(|c| c.way_ids == vec![3])
            .expect("expected open synthetic circuit for normally_open way 3");
        assert!(open_c.non_bridging);
        assert_eq!(
            open_c.non_bridging_reason,
            Some(NonBridgingReason::TaggedOpen)
        );
        assert_eq!(
            out.edges
                .iter()
                .filter(|e| e.link_kind == CircuitLinkKind::OpenTie
                    && (e.circuit_a == open_c.circuit_id || e.circuit_b == open_c.circuit_id))
                .count(),
            2,
            "open synthetic circuit must emit OpenTie edges on both ends"
        );

        // Transition station must NOT spatially bridge DC ways 5 and 6
        assert!(
            !out.edges.iter().any(|e| e.via_osm_id == 7002),
            "Transition substation must be pass-through only (no spatial DC bridging)"
        );
    }

    #[test]
    fn mapped_circuit_propagates_single_circuit_open_and_switchable_ways_without_opening_shared_pylons()
     {
        let mut open_way = make_line(10, Some(69_000), &[1, 2]);
        open_way.normally_open = true;

        let mut switchable_way = make_line(20, Some(345_000), &[3, 4]);
        switchable_way.is_switchable = true;

        // Shared-pylon way referenced by 2 mapped circuits must not open either circuit.
        let mut shared_open = make_line(30, Some(230_000), &[5, 6]);
        shared_open.normally_open = true;

        let mapped = vec![
            MappedCircuitInput {
                osm_id: 8756002,
                rel_kind: MappedRelationKind::Circuit,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(69_000),
                voltage_pretty: Some("69 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![10],
                substation_refs: vec![],
                substation_names: vec![],
            },
            MappedCircuitInput {
                osm_id: 13038634,
                rel_kind: MappedRelationKind::Circuit,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(345_000),
                voltage_pretty: Some("345 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![20],
                substation_refs: vec![],
                substation_names: vec![],
            },
            MappedCircuitInput {
                osm_id: 99001,
                rel_kind: MappedRelationKind::Circuit,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(230_000),
                voltage_pretty: Some("230 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![30],
                substation_refs: vec![],
                substation_names: vec![],
            },
            MappedCircuitInput {
                osm_id: 99002,
                rel_kind: MappedRelationKind::Circuit,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(230_000),
                voltage_pretty: Some("230 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![30],
                substation_refs: vec![],
                substation_names: vec![],
            },
        ];

        let out = solve_circuits(
            &[open_way, switchable_way, shared_open],
            &HashMap::new(),
            &HashSet::new(),
            &[],
            &mapped,
        );

        let c_open = out
            .circuits
            .iter()
            .find(|c| c.circuit_id == 8756002)
            .unwrap();
        assert!(c_open.non_bridging);
        assert_eq!(
            c_open.non_bridging_reason,
            Some(NonBridgingReason::TaggedOpen)
        );
        assert!(!c_open.is_active_ac());

        let c_sw = out
            .circuits
            .iter()
            .find(|c| c.circuit_id == 13038634)
            .unwrap();
        assert!(c_sw.non_bridging);
        assert_eq!(
            c_sw.non_bridging_reason,
            Some(NonBridgingReason::TaggedSwitchable)
        );
        assert!(!c_sw.is_active_ac());

        assert!(
            out.circuits
                .iter()
                .find(|c| c.circuit_id == 99001)
                .unwrap()
                .is_active_ac()
        );
        assert!(
            out.circuits
                .iter()
                .find(|c| c.circuit_id == 99002)
                .unwrap()
                .is_active_ac()
        );
    }

    #[test]
    fn four_endpoint_split_tower_and_multi_voltage_branch_are_not_false_anomalies() {
        // Node 500: 4 way endpoints meeting at a loop-in/out tap tower on a 287/230 kV
        // double-circuit corridor -> must NOT be flagged as UnmarkedCrossing or VoltageMismatch.
        let mut dc_in = make_line(1, Some(287_000), &[10, 500]);
        dc_in.voltages = vec![287_000, 230_000];
        let mut dc_out = make_line(2, Some(287_000), &[500, 20]);
        dc_out.voltages = vec![287_000, 230_000];
        let tap_a = make_line(3, Some(230_000), &[500, 30]);
        let tap_b = make_line(4, Some(230_000), &[500, 40]);

        // Node 600: single-circuit 287 kV way directly touching single-circuit 230 kV way ->
        // genuine disjoint voltage mismatch, MUST still be flagged.
        let sc_287 = make_line(5, Some(287_000), &[20, 600]);
        let sc_230 = make_line(6, Some(230_000), &[600, 70]);

        let out = solve_circuits(
            &[dc_in, dc_out, tap_a, tap_b, sc_287, sc_230],
            &HashMap::new(),
            &HashSet::new(),
            &[],
            &[],
        );
        let syn = out
            .circuits
            .iter()
            .find(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
            .expect("expected synthetic circuit");
        assert!(
            !syn.anomalies.iter().any(|a| a.node_id == 500),
            "4-endpoint double-circuit split tower 500 should not be flagged, got {:?}",
            syn.anomalies
        );
        assert!(
            syn.anomalies
                .iter()
                .any(|a| a.node_id == 600 && a.kind == AnomalyKind::VoltageMismatch),
            "disjoint 287 kV / 230 kV junction 600 must still be flagged as VoltageMismatch, got {:?}",
            syn.anomalies
        );
    }

    #[test]
    fn unsplit_line_entering_detailed_substation_splits_and_emits_qa_anomaly() {
        let sub_key = ('W', 51799304);
        // W101: unsplit incoming 230 kV line with 2 outside nodes (1, 2) and 4 inside nodes
        // (3, 4, 5, 6), branching at interior inside node 4 to covered bay W102.
        let mut unsplit = make_line(101, Some(230_000), &[1, 2, 3, 4, 5, 6]);
        unsplit.length_km = 10.0;
        unsplit.sub_spans = vec![SubstationBoundarySpan {
            sub_key,
            start_idx: 2,
            end_idx: 5,
            has_interior_equip: true,
        }];

        // W102: short covered internal bay touching W101 at interior node 4 (previously
        // orphaned as a separate bus section when W101 was left external).
        let mut covered_bay = make_line(102, Some(230_000), &[4, 7]);
        covered_bay.in_substation = Some(sub_key);

        // W103: normal incoming line with portal (node 11) + busbar tap (node 7) inside
        // polygon, zero interior branches/equipment -> must NOT split or flag an anomaly.
        let mut normal_in = make_line(103, Some(230_000), &[10, 11, 7]);
        normal_in.sub_spans = vec![SubstationBoundarySpan {
            sub_key,
            start_idx: 1,
            end_idx: 2,
            has_interior_equip: false,
        }];

        // W104: flyover crossing polygon with 2 inside nodes (21, 22) and zero branches/equip
        // -> must NOT split or attach to substation.
        let mut flyover = make_line(104, Some(230_000), &[20, 21, 22, 23]);
        flyover.sub_spans = vec![SubstationBoundarySpan {
            sub_key,
            start_idx: 1,
            end_idx: 2,
            has_interior_equip: false,
        }];

        let sub = SubstationInput {
            osm_type: 'W',
            osm_id: 51799304,
            name: Some("Ross Substation".to_owned()),
            max_voltage: Some(230_000),
            voltage_pretty: Some("230 kV".to_owned()),
            lat: 45.66,
            lon: -122.66,
            bbox: [-122.67, 45.65, -122.65, 45.67],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Detailed,
            has_internal_wiring: true,
            has_barriers: false,
            inferred_converter: false,
            way_ends: vec![(101, Some(false)), (103, Some(false))],
        };

        let out = solve_circuits(
            &[unsplit, covered_bay, normal_in, flyover],
            &HashMap::new(),
            &HashSet::new(),
            &[sub],
            &[],
        );

        // W101 must split into 2 contiguous runs: [0..=2] (external) and [2..=5] (internal).
        let (rs, re) = out.line_run_range[0];
        assert_eq!(re - rs, 2);
        assert_eq!(&out.line_runs[rs..re], &[(0, 2), (2, 5)]);

        // Ross must have 1 single unified fine section containing W101's inside run + W102.
        let sections: Vec<&SolvedCircuit> = out
            .circuits
            .iter()
            .filter(|c| c.kind == SolvedCircuitKind::SyntheticBusFine)
            .collect();
        assert_eq!(
            sections.len(),
            1,
            "W101 inside + W102 must merge into 1 section"
        );
        assert!(
            sections[0]
                .anomalies
                .iter()
                .any(|a| a.node_id == 3 && a.kind == AnomalyKind::UnsplitSubstationLine),
            "substation section must carry UnsplitSubstationLine QA anomaly at boundary node 3"
        );

        // External run of W101 must be a SyntheticCircuit linked to Ross with boundary anomaly.
        let ext_cid = out.run_circuits[rs].expect("external run circuit");
        let ext_c = out
            .circuits
            .iter()
            .find(|c| c.circuit_id == ext_cid)
            .unwrap();
        assert_eq!(ext_c.kind, SolvedCircuitKind::SyntheticCircuit);
        assert!(
            ext_c
                .substation_names
                .contains(&"Ross Substation".to_owned())
        );
        assert!(
            ext_c
                .anomalies
                .iter()
                .any(|a| a.node_id == 3 && a.kind == AnomalyKind::UnsplitSubstationLine),
            "external link must carry UnsplitSubstationLine QA anomaly at boundary node 3"
        );

        // Normal incoming line W103 and flyover W104 must NOT split and carry NO anomalies.
        assert_eq!(out.line_run_range[2].1 - out.line_run_range[2].0, 1);
        assert_eq!(out.line_run_range[3].1 - out.line_run_range[3].0, 1);
        let normal_cid = out.run_circuits[out.line_run_range[2].0].unwrap();
        let flyover_cid = out.run_circuits[out.line_run_range[3].0].unwrap();
        assert_ne!(
            normal_cid, ext_cid,
            "W101 and W103 must be separate external links"
        );
        assert_ne!(flyover_cid, ext_cid);
        assert!(
            out.circuits
                .iter()
                .find(|c| c.circuit_id == normal_cid)
                .unwrap()
                .anomalies
                .is_empty()
        );
        assert!(
            out.circuits
                .iter()
                .find(|c| c.circuit_id == flyover_cid)
                .unwrap()
                .anomalies
                .is_empty()
        );
    }
}
