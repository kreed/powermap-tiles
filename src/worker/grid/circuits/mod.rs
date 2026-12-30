mod edges;
mod mapped;
mod synthesize;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use tracing::info;

use super::seeds::{Dsu, LineFreq};
pub use super::types::*;

pub(super) type SubKey = (char, i64);
pub(super) type BoundarySplit = (i64, SubKey);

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

pub(super) fn alloc_synthetic_id(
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

pub(super) fn line_voltages(line: &LineInput) -> Vec<i32> {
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
pub(super) fn has_voltage_mismatch<'a>(ways: impl IntoIterator<Item = &'a LineInput>) -> bool {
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

pub(super) fn push_line_voltages(dst: &mut Vec<i32>, line: &LineInput) {
    if !line.voltages.is_empty() {
        dst.extend(line.voltages.iter().copied());
    } else if let Some(v) = line.max_voltage {
        dst.push(v);
    }
}

pub(super) fn merge_bbox(acc: &mut Option<[f64; 4]>, b: [f64; 4]) {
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

pub(super) fn merge_freq(freqs: impl IntoIterator<Item = LineFreq>) -> (LineFreq, bool) {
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

pub(super) fn has_freq_conflict_iter(freqs: impl IntoIterator<Item = LineFreq>) -> bool {
    merge_freq(freqs).1
}

/// Extract the terminal node ID(s) of a way at start, end, or both ends (deduped).
pub(super) fn way_end_nodes(nodes: &[i64], is_start: Option<bool>) -> Vec<i64> {
    let mut out = Vec::with_capacity(2);
    match is_start {
        Some(true) => {
            if let Some(&nid) = nodes.first() {
                out.push(nid);
            }
        }
        Some(false) => {
            if let Some(&nid) = nodes.last() {
                out.push(nid);
            }
        }
        None => {
            if let Some(&nid) = nodes.first() {
                out.push(nid);
            }
            if let Some(&nid) = nodes.last()
                && !out.contains(&nid)
            {
                out.push(nid);
            }
        }
    }
    out
}

/// Vertex-weighted fractional length (km) of a single run along its parent way.
pub(super) fn run_length_km(
    lines: &[LineInput],
    runs: &[WayRun],
    line_run_range: &[(usize, usize)],
    ridx: usize,
) -> f64 {
    let r = &runs[ridx];
    let l = &lines[r.line_idx];
    let (rs, re) = line_run_range[r.line_idx];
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

pub(super) struct Stage1Ctx<'a> {
    pub(super) lines: &'a [LineInput],
    pub(super) blocked_nodes: &'a HashMap<i64, BarrierKind>,
    pub(super) crossing_nodes: &'a HashSet<i64>,
    pub(super) substations: &'a [SubstationInput],
    pub(super) way_to_idx: HashMap<i64, usize>,
    pub(super) sub_by_key: HashMap<SubKey, usize>,
    pub(super) used_ids: HashSet<i64>,
    pub(super) circuits: Vec<SolvedCircuit>,
    /// Global run indices in `self.runs` owned by each circuit (parallel to `self.circuits`).
    pub(super) circuit_run_indices: Vec<Vec<usize>>,
    pub(super) circuit_id_to_idx: HashMap<i64, usize>,
    pub(super) members: Vec<SolvedCircuitMember>,
    pub(super) edges: Vec<SolvedCircuitEdge>,
    pub(super) seen_edges: HashSet<(i64, i64, CircuitLinkKind, i64)>,
    pub(super) solved_substations: Vec<SolvedSubstation>,

    // Mapped-circuit & open-circuit way coverage
    pub(super) line_active_mapped: Vec<Vec<i64>>,
    pub(super) line_active_dc_mapped: Vec<Vec<i64>>,
    pub(super) line_open_ac: Vec<Vec<i64>>,
    pub(super) line_has_open_mapped: Vec<bool>,
    pub(super) line_all_mapped_circuits: Vec<Vec<i64>>,
    pub(super) line_is_multi_mapped: Vec<bool>,
    pub(super) multi_interior_nodes: HashSet<i64>,
    pub(super) multi_any_nodes: HashSet<i64>,

    // Unmapped runs & substation terminal lookup
    pub(super) runs: Vec<WayRun>,
    pub(super) line_run_range: Vec<(usize, usize)>,
    pub(super) run_boundary_splits: HashMap<usize, Vec<BoundarySplit>>,
    pub(super) boundary_split_nodes: HashSet<i64>,
    pub(super) sub_terminal_nodes: HashSet<i64>,
    pub(super) way_end_subs: HashMap<(usize, bool), Vec<usize>>,
    pub(super) sub_internal_runs: HashMap<SubKey, Vec<usize>>,
    pub(super) sub_internal_nodes: HashSet<i64>,

    // Coarse-substation bypass suppression & substation incident map
    pub(super) substation_incident_circuits: HashMap<SubKey, Vec<i64>>,
    pub(super) coarse_bus_members: HashMap<i64, HashSet<i64>>,
    pub(super) coarse_sub_terminal_buses: HashMap<i64, Vec<i64>>,

    // Counters
    pub(super) freq_blocked_nodes: usize,
    pub(super) freq_blocked_subs: usize,
    pub(super) multi_circuit_ways: usize,
    pub(super) open_circuit_ways: usize,
    pub(super) circuit_partitioned_nodes: usize,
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
            circuit_run_indices: Vec::new(),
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
            line_run_range: vec![(0, 0); n],
            run_boundary_splits: HashMap::new(),
            boundary_split_nodes: HashSet::new(),
            sub_terminal_nodes: HashSet::new(),
            way_end_subs: HashMap::new(),
            sub_internal_runs: HashMap::new(),
            sub_internal_nodes: HashSet::new(),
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

    pub(super) fn push_circuit(
        &mut self,
        circuit: SolvedCircuit,
        run_indices: Vec<usize>,
    ) -> usize {
        let cid = circuit.circuit_id;
        let cidx = self.circuits.len();
        self.circuits.push(circuit);
        self.circuit_run_indices.push(run_indices);
        self.circuit_id_to_idx.insert(cid, cidx);
        cidx
    }

    pub(super) fn push_edge(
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

    /// Emit pairwise edges across `cids`: full clique when `cids.len() <= max_clique`,
    /// or bounded star from `cids[0]` when fan-out exceeds `max_clique` so high-fan-out
    /// barriers never silently drop all edges.
    pub(super) fn emit_pairwise_edges(
        &mut self,
        cids: &[i64],
        kind: CircuitLinkKind,
        via_type: Option<char>,
        via_id: i64,
        weight: u32,
        max_clique: usize,
    ) {
        if cids.len() < 2 {
            return;
        }
        if cids.len() <= max_clique {
            for i in 0..cids.len() {
                for j in (i + 1)..cids.len() {
                    self.push_edge(cids[i], cids[j], kind, via_type, via_id, weight);
                }
            }
        } else {
            let hub = cids[0];
            for &other in &cids[1..] {
                self.push_edge(hub, other, kind, via_type, via_id, weight);
            }
        }
    }

    /// Emit `FrequencyBarrier` edges between 50 Hz and 60 Hz circuits meeting at a
    /// node or coarse substation (full bipartite pairs up to `max_clique`, else bounded
    /// star from one representative of each frequency so every conflicting circuit gets
    /// a visible barrier edge).
    pub(super) fn emit_frequency_barrier_edges(
        &mut self,
        cids: &[i64],
        via_type: Option<char>,
        via_id: i64,
        max_clique: usize,
    ) {
        let mut hz50 = Vec::new();
        let mut hz60 = Vec::new();
        for &cid in cids {
            if let Some(&ci) = self.circuit_id_to_idx.get(&cid) {
                match self.circuits[ci].freq {
                    LineFreq::Hz50 => hz50.push(cid),
                    LineFreq::Hz60 => hz60.push(cid),
                    _ => {}
                }
            }
        }
        if hz50.is_empty() || hz60.is_empty() {
            return;
        }
        if cids.len() <= max_clique {
            for &a in &hz50 {
                for &b in &hz60 {
                    self.push_edge(a, b, CircuitLinkKind::FrequencyBarrier, via_type, via_id, 0);
                }
            }
        } else {
            let rep50 = hz50[0];
            let rep60 = hz60[0];
            for &b in &hz60 {
                self.push_edge(
                    rep50,
                    b,
                    CircuitLinkKind::FrequencyBarrier,
                    via_type,
                    via_id,
                    0,
                );
            }
            for &a in &hz50[1..] {
                self.push_edge(
                    a,
                    rep60,
                    CircuitLinkKind::FrequencyBarrier,
                    via_type,
                    via_id,
                    0,
                );
            }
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

        for (cidx, c) in self.circuits.iter_mut().enumerate() {
            let counts = if c.is_active_ac() {
                &mapped_ac_count
            } else if c.is_dc && !c.non_bridging {
                &mapped_dc_count
            } else {
                c.effective_km = 0.0;
                continue;
            };

            let run_indices = &self.circuit_run_indices[cidx];
            let eff: f64 = if !run_indices.is_empty() {
                // Disjoint unmapped way runs never overlap across circuits; each run
                // contributes its vertex-weighted fractional slice of `length_km`.
                run_indices
                    .iter()
                    .map(|&ridx| run_length_km(lines, runs, line_run_range, ridx))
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

        let line_runs = self
            .runs
            .iter()
            .map(|r| (r.geom_start, r.geom_end))
            .collect();
        let run_circuits = self.runs.iter().map(|r| r.circuit_id).collect();
        CircuitSolveOutput {
            circuits: self.circuits,
            members: self.members,
            edges: self.edges,
            substations: self.solved_substations,
            line_runs,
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
    let t_total = Instant::now();
    let mut ctx = Stage1Ctx::new(
        lines,
        blocked_nodes,
        crossing_nodes,
        substations,
        mapped_circuits.len(),
    );
    let init_ms = t_total.elapsed().as_millis() as u64;

    let t = Instant::now();
    ctx.resolve_mapped_circuits(mapped_circuits);
    let mapped_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    ctx.split_unmapped_ways();
    let split_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    ctx.synthesize_fine_substation_buses();
    let fine_bus_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    ctx.synthesize_inter_substation_circuits();
    let syn_ac_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    ctx.synthesize_dc_circuits();
    let syn_dc_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    ctx.synthesize_open_circuits();
    let syn_open_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    ctx.synthesize_coarse_substation_buses();
    let coarse_bus_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    ctx.emit_edges();
    let edges_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    let out = ctx.finish();
    let finish_ms = t.elapsed().as_millis() as u64;

    if lines.len() >= 10_000 {
        info!(
            init_ms,
            mapped_ms,
            split_ms,
            fine_bus_ms,
            syn_ac_ms,
            syn_dc_ms,
            syn_open_ms,
            coarse_bus_ms,
            edges_ms,
            finish_ms,
            total_ms = t_total.elapsed().as_millis() as u64,
            "Stage 1 pure-Rust pass breakdown"
        );
    }
    out
}
