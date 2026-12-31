use std::collections::{HashMap, HashSet};

use super::super::seeds::{CORE_MIN_VOLTAGE, Dsu, LineFreq};
use super::{
    BarrierKind, CircuitLinkKind, CircuitNote, CircuitNoteKind, NonBridgingReason,
    RunBoundarySplit, SolvedCircuit, SolvedCircuitKind, SolvedSubstation, Stage1Ctx, SubKey,
    SubstationBoundarySpan, SubstationDetail, SubstationRole, SubstationSolverNote, SyntheticIdTag,
    WayRun, alloc_synthetic_id, collect_distinct_voltages, collect_endpoint_substation_names,
    has_freq_conflict_iter, merge_bbox, merge_freq, push_line_voltages, run_length_km,
    way_end_nodes,
};

struct OpenRun {
    start: usize,
    geom_start: usize,
    sub: Option<SubKey>,
    bnds: Vec<RunBoundarySplit>,
}

struct RawRun {
    start: usize,
    end: usize,
    geom_start: usize,
    geom_end: usize,
    is_start: bool,
    is_end: bool,
    in_substation: Option<SubKey>,
    bnds: Vec<RunBoundarySplit>,
}

/// Shared descriptor for assembling a synthetic circuit from runs or whole lines.
struct SyntheticCircuitSpec {
    cid: i64,
    kind: SolvedCircuitKind,
    is_dc: bool,
    non_bridging_reason: Option<NonBridgingReason>,
    substation_idx: Option<usize>,
    bus_index: Option<i32>,
    bus_count: Option<i32>,
}

impl Stage1Ctx<'_> {
    /// Pass 2: Split unmapped AC and DC ways at interior blocked nodes (and at
    /// `Detailed` substation boundaries for unsplit lines carrying internal
    /// substation topology) into runs, and index substation terminal nodes.
    pub(super) fn split_unmapped_ways(&mut self) {
        let mut node_way_count: HashMap<i64, usize> = HashMap::new();
        for l in self.lines {
            if l.is_dc() {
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
                || matches!(l.freq, LineFreq::Traction | LineFreq::Mixed)
            {
                continue;
            }
            let is_dc = l.is_dc();
            if (is_dc || l.in_substation.is_none())
                && l.max_voltage.is_none_or(|v| v < CORE_MIN_VOLTAGE)
            {
                continue;
            }

            let is_barrier_for_line = |nid: &i64| -> bool {
                match self.blocked_nodes.get(nid) {
                    Some(BarrierKind::OpaqueConverterYard) => !is_dc,
                    Some(_) => true,
                    None => false,
                }
            };

            let qualified_spans: Vec<SubstationBoundarySpan> =
                if !is_dc && l.in_substation.is_none() && !l.sub_spans.is_empty() {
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
                            lo <= hi
                                && (lo..=hi).any(|pos| {
                                    let nid = l.nodes[pos];
                                    node_way_count.get(&nid).copied().unwrap_or(0) > 1
                                        || self.blocked_nodes.contains_key(&nid)
                                })
                        })
                        .collect()
                } else {
                    Vec::new()
                };

            let node_sub_at = |pos: usize| -> Option<SubKey> {
                l.in_substation.or_else(|| {
                    qualified_spans
                        .iter()
                        .find(|s| pos >= s.start_idx && pos <= s.end_idx)
                        .map(|s| s.sub_key)
                })
            };

            let run_range_start = self.runs.len();
            let mut raw_runs: Vec<RawRun> = Vec::new();
            if l.nodes.is_empty() {
                raw_runs.push(RawRun {
                    start: 0,
                    end: 0,
                    geom_start: 0,
                    geom_end: 0,
                    is_start: true,
                    is_end: true,
                    in_substation: l.in_substation,
                    bnds: Vec::new(),
                });
            } else {
                let mut cur: Option<OpenRun> = None;
                let mut pending_geom_start: Option<usize> = None;

                for (pos, &nid) in l.nodes.iter().enumerate() {
                    if is_barrier_for_line(&nid) {
                        if let Some(open) = cur.take() {
                            raw_runs.push(RawRun {
                                start: open.start,
                                end: pos,
                                geom_start: open.geom_start,
                                geom_end: pos,
                                is_start: open.start == 0,
                                is_end: false,
                                in_substation: open.sub,
                                bnds: open.bnds,
                            });
                        }
                        pending_geom_start = Some(pos);
                        continue;
                    }
                    let pos_sub = node_sub_at(pos);
                    match cur {
                        None => {
                            cur = Some(OpenRun {
                                start: pos,
                                geom_start: pending_geom_start.take().unwrap_or(pos),
                                sub: pos_sub,
                                bnds: Vec::new(),
                            });
                        }
                        Some(mut open) if open.sub != pos_sub => match (open.sub, pos_sub) {
                            (None, Some(sub_key)) => {
                                open.bnds.push((nid, sub_key));
                                raw_runs.push(RawRun {
                                    start: open.start,
                                    end: pos + 1,
                                    geom_start: open.geom_start,
                                    geom_end: pos,
                                    is_start: open.start == 0,
                                    is_end: false,
                                    in_substation: None,
                                    bnds: open.bnds,
                                });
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
                                raw_runs.push(RawRun {
                                    start: open.start,
                                    end: pos,
                                    geom_start: open.geom_start,
                                    geom_end: bpos,
                                    is_start: open.start == 0,
                                    is_end: false,
                                    in_substation: Some(sub_key),
                                    bnds: open.bnds,
                                });
                                cur = Some(OpenRun {
                                    start: bpos,
                                    geom_start: bpos,
                                    sub: None,
                                    bnds: vec![(bnid, sub_key)],
                                });
                            }
                            (Some(sub_a), Some(sub_b)) => {
                                // Adjacent detailed substation spans on the same unsplit way:
                                // close `sub_a` through boundary vertex `pos` (shared with `sub_b`
                                // for gap-free geometry) and record boundary splits on both runs.
                                open.bnds.push((nid, sub_a));
                                raw_runs.push(RawRun {
                                    start: open.start,
                                    end: pos + 1,
                                    geom_start: open.geom_start,
                                    geom_end: pos,
                                    is_start: open.start == 0,
                                    is_end: false,
                                    in_substation: Some(sub_a),
                                    bnds: open.bnds,
                                });
                                cur = Some(OpenRun {
                                    start: pos,
                                    geom_start: pos,
                                    sub: Some(sub_b),
                                    bnds: vec![(nid, sub_b)],
                                });
                            }
                            (None, None) => unreachable!(),
                        },
                        Some(open) => cur = Some(open),
                    }
                }
                if let Some(open) = cur {
                    raw_runs.push(RawRun {
                        start: open.start,
                        end: l.nodes.len(),
                        geom_start: open.geom_start,
                        geom_end: l.nodes.len() - 1,
                        is_start: open.start == 0,
                        is_end: true,
                        in_substation: open.sub,
                        bnds: open.bnds,
                    });
                }
            }

            for (local_run_idx, rr) in raw_runs.into_iter().enumerate() {
                let global_idx = self.runs.len();
                if !rr.bnds.is_empty() {
                    for &(bnid, _) in &rr.bnds {
                        self.boundary_split_nodes.insert(bnid);
                    }
                    self.run_boundary_splits.insert(global_idx, rr.bnds);
                }
                self.runs.push(WayRun {
                    line_idx: idx,
                    run_idx: local_run_idx,
                    start: rr.start,
                    end: rr.end,
                    geom_start: rr.geom_start,
                    geom_end: rr.geom_end,
                    is_start: rr.is_start,
                    is_end: rr.is_end,
                    in_substation: rr.in_substation,
                    circuit_id: None,
                });
            }
            self.line_run_range[idx] = (run_range_start, self.runs.len());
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
                    if let Some(&nid) = if at_start {
                        nodes.first()
                    } else {
                        nodes.last()
                    } {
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

    fn collect_sorted_run_components(
        &self,
        run_indices: &[usize],
        dsu: &mut Dsu,
    ) -> Vec<Vec<usize>> {
        let mut comps: HashMap<usize, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in run_indices.iter().enumerate() {
            comps.entry(dsu.find(local_i)).or_default().push(ridx);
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
        comp_list
    }

    /// Group a slice of run indices into connected components across shared non-crossing
    /// nodes (skipping frequency conflicts), returning components deterministically sorted
    /// by `(anchor_way_osm_id, anchor_run_idx)`.
    fn group_runs_by_shared_nodes(&mut self, run_indices: &[usize]) -> Vec<Vec<usize>> {
        let mut dsu = Dsu::new(run_indices.len());
        let mut node_to_local: HashMap<i64, Vec<usize>> = HashMap::new();
        for (local_i, &ridx) in run_indices.iter().enumerate() {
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
                    .map(|&li| self.lines[self.runs[run_indices[li]].line_idx].freq),
            ) {
                self.freq_blocked_nodes += 1;
                continue;
            }
            let first = inc[0];
            for &other in &inc[1..] {
                dsu.union(first, other);
            }
        }
        self.collect_sorted_run_components(run_indices, &mut dsu)
    }

    /// Emit a synthetic circuit (`InternalPathDetailed`, `SyntheticCircuit` AC/DC/open)
    /// from either a sorted list of global run indices (`is_runs = true`) or whole
    /// line indices (`is_runs = false`, used by `synthesize_open_circuits`).
    fn emit_synthetic_circuit(
        &mut self,
        indices: Vec<usize>,
        is_runs: bool,
        spec: SyntheticCircuitSpec,
    ) {
        let anchor_li = if is_runs {
            self.runs[indices[0]].line_idx
        } else {
            indices[0]
        };
        let anchor_way = self.lines[anchor_li].osm_id;
        let anchor_is_split =
            is_runs && (self.line_run_range[anchor_li].1 - self.line_run_range[anchor_li].0) > 1;

        let sub_ref = spec.substation_idx.map(|sidx| &self.substations[sidx]);
        let mut length_km = 0.0;
        let mut max_voltage: Option<i32> = None;
        let mut comp_voltages = Vec::new();
        let mut bbox: Option<[f64; 4]> = sub_ref.map(|s| s.bbox);
        let mut lat_sum = 0.0;
        let mut lon_sum = 0.0;
        let mut way_ids_set = Vec::with_capacity(indices.len());
        let mut freqs = Vec::with_capacity(indices.len());
        let mut freq_raw: Option<String> = None;
        let mut touched_sub_indices = Vec::new();
        let mut notes: Vec<CircuitNote> = Vec::new();
        let mut seen_split_nodes: HashSet<i64> = HashSet::new();

        for &idx in &indices {
            let (li, len, at_start, at_end) = if is_runs {
                self.runs[idx].circuit_id = Some(spec.cid);
                let r = &self.runs[idx];
                (
                    r.line_idx,
                    run_length_km(self.lines, &self.runs, &self.line_run_range, idx),
                    r.is_start,
                    r.is_end,
                )
            } else {
                self.line_open_ac[idx].push(spec.cid);
                (idx, self.lines[idx].length_km, true, true)
            };
            let l = &self.lines[li];
            length_km += len;
            max_voltage = max_voltage.max(l.max_voltage);
            push_line_voltages(&mut comp_voltages, l);
            if sub_ref.is_none() || l.in_substation.is_some() {
                merge_bbox(&mut bbox, l.bbox);
            }
            lat_sum += l.lat;
            lon_sum += l.lon;
            way_ids_set.push(l.osm_id);
            freqs.push(l.freq);
            if freq_raw.is_none() {
                freq_raw = l.frequency_raw.clone();
            }

            if sub_ref.is_none() {
                if at_start && let Some(slist) = self.way_end_subs.get(&(li, true)) {
                    touched_sub_indices.extend(slist.iter().copied());
                }
                if at_end && let Some(slist) = self.way_end_subs.get(&(li, false)) {
                    touched_sub_indices.extend(slist.iter().copied());
                }
            }
            if is_runs && let Some(bnds) = self.run_boundary_splits.get(&idx) {
                for &(bnid, sub_key) in bnds {
                    if sub_ref.is_none()
                        && let Some(&sidx) = self.sub_by_key.get(&sub_key)
                    {
                        touched_sub_indices.push(sidx);
                    }
                    if seen_split_nodes.insert(bnid) {
                        notes.push(CircuitNote {
                            kind: CircuitNoteKind::BoundarySplit,
                            node_id: bnid,
                            way_id: l.osm_id,
                        });
                    }
                }
            }
        }
        way_ids_set.sort_unstable();
        way_ids_set.dedup();
        notes.sort_unstable_by_key(|n| n.node_id);

        let (sub_names, lat, lon, eff_max_voltage, voltages) = if let Some(sub) = sub_ref {
            let sub_key = (sub.osm_type, sub.osm_id);
            let sub_name = sub.name.clone();
            let sub_lat = sub.lat;
            let sub_lon = sub.lon;
            let eff_max_v = max_voltage.or(sub.max_voltage);
            let mut vs = collect_distinct_voltages(comp_voltages).1;
            if vs.is_empty() {
                vs = collect_distinct_voltages(sub.voltages.iter().copied()).1;
            }
            if vs.is_empty()
                && let Some(v) = eff_max_v.filter(|&v| v > 0)
            {
                vs.push(v);
            }
            self.push_sub_member(spec.cid, sub_key);
            (
                sub_name.filter(|n| !n.is_empty()).into_iter().collect(),
                sub_lat,
                sub_lon,
                eff_max_v,
                vs,
            )
        } else {
            touched_sub_indices.sort_unstable();
            touched_sub_indices.dedup();
            let mut named = Vec::new();
            let mut unnamed = 0usize;
            for &sidx in &touched_sub_indices {
                let s = &self.substations[sidx];
                self.push_sub_member(spec.cid, (s.osm_type, s.osm_id));
                match s.name.as_deref().filter(|n| !n.is_empty()) {
                    Some(name) => named.push(name.to_owned()),
                    None => unnamed += 1,
                }
            }
            let names =
                collect_endpoint_substation_names(named, touched_sub_indices.len(), unnamed);
            let mut vs = collect_distinct_voltages(comp_voltages).1;
            if vs.is_empty()
                && let Some(v) = max_voltage.filter(|&v| v > 0)
            {
                vs.push(v);
            }
            (
                names,
                lat_sum / indices.len() as f64,
                lon_sum / indices.len() as f64,
                max_voltage,
                vs,
            )
        };

        let (eff_freq, eff_freq_raw) = if spec.is_dc {
            (LineFreq::Dc, Some("0".to_owned()))
        } else {
            (merge_freq(freqs).0, freq_raw)
        };

        let sub_ref = spec.substation_idx.map(|sidx| &self.substations[sidx]);
        self.push_circuit(
            SolvedCircuit {
                circuit_id: spec.cid,
                kind: spec.kind,
                non_bridging_reason: spec.non_bridging_reason,
                non_bridging_via_node_id: None,
                substation_osm_type: sub_ref.map(|s| s.osm_type),
                substation_osm_id: sub_ref.map(|s| s.osm_id),
                bus_index: spec.bus_index,
                bus_count: spec.bus_count,
                max_voltage: eff_max_voltage,
                voltages,
                freq: eff_freq,
                frequency_raw: eff_freq_raw,
                length_km: (length_km * 10.0).round() / 10.0,
                effective_km: 0.0,
                lat,
                lon,
                bbox: bbox.unwrap_or([lon, lat, lon, lat]),
                substation_names: sub_names,
                anchor_osm_id: anchor_way,
                anchor_is_split,
                way_ids: way_ids_set,
                notes,
            },
            if is_runs { indices } else { Vec::new() },
        );
    }

    /// Pass 3: Synthesize electrical bus islands (`synthetic_bus_fine`) inside
    /// finely mapped substations.
    pub(super) fn synthesize_fine_substation_buses(&mut self) {
        for (run_global_idx, r) in self.runs.iter().enumerate() {
            if let Some(sub_key) = r.in_substation {
                self.sub_internal_runs
                    .entry(sub_key)
                    .or_default()
                    .push(run_global_idx);
                for &nid in &self.lines[r.line_idx].nodes[r.start..r.end] {
                    if !self.crossing_nodes.contains(&nid) {
                        self.sub_internal_nodes.insert(nid);
                    }
                }
            }
        }

        for sidx in 0..self.substations.len() {
            let sub = &self.substations[sidx];
            if sub.detail != SubstationDetail::Detailed || sub.role == SubstationRole::Transition {
                continue;
            }
            let sub_key = (sub.osm_type, sub.osm_id);
            let Some(sub_run_indices) = self.sub_internal_runs.get(&sub_key).cloned() else {
                continue;
            };
            if sub_run_indices.is_empty() {
                continue;
            }

            let mut island_list: Vec<(Option<i32>, i64, usize, Vec<usize>)> = self
                .group_runs_by_shared_nodes(&sub_run_indices)
                .into_iter()
                .map(|rlist| {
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
            for (bus_pos, (_max_v, anchor_way, anchor_run, rlist)) in
                island_list.into_iter().enumerate()
            {
                let cid = alloc_synthetic_id(
                    &mut self.used_ids,
                    SyntheticIdTag::FineBus,
                    sub_key.0,
                    sub_key.1 ^ anchor_way.rotate_left(13),
                    anchor_run as i64,
                );
                self.emit_synthetic_circuit(
                    rlist,
                    true,
                    SyntheticCircuitSpec {
                        cid,
                        kind: SolvedCircuitKind::InternalPathDetailed,
                        is_dc: false,
                        non_bridging_reason: None,
                        substation_idx: Some(sidx),
                        bus_index: Some((bus_pos + 1) as i32),
                        bus_count: Some(bus_count),
                    },
                );
            }
        }
    }

    /// Pass 4: Synthesize inter-substation circuits (`synthetic_circuit`) over
    /// unmapped external runs.
    pub(super) fn synthesize_inter_substation_circuits(&mut self) {
        let ext_run_indices: Vec<usize> = (0..self.runs.len())
            .filter(|&ri| {
                self.runs[ri].circuit_id.is_none()
                    && !self.lines[self.runs[ri].line_idx].is_dc()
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

        for (nid, mut inc) in ext_node_to_local {
            inc.sort_unstable();
            inc.dedup();
            if inc.len() < 2
                || self.sub_terminal_nodes.contains(&nid)
                || self.sub_internal_nodes.contains(&nid)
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

            let first = inc[0];
            for &other in &inc[1..] {
                ext_dsu.union(first, other);
            }
        }

        self.emit_run_dsu_components(&ext_run_indices, &mut ext_dsu, false);
    }

    /// Pass 4b: Synthesize unmapped bulk DC circuits (`synthetic_circuit`, `freq == Dc`)
    /// so HVDC corridors are first-class Stage 1 graph nodes.
    pub(super) fn synthesize_dc_circuits(&mut self) {
        let dc_run_indices: Vec<usize> = (0..self.runs.len())
            .filter(|&ri| {
                self.runs[ri].circuit_id.is_none() && self.lines[self.runs[ri].line_idx].is_dc()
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

        self.emit_run_dsu_components(&dc_run_indices, &mut dc_dsu, true);
    }

    fn emit_run_dsu_components(&mut self, run_indices: &[usize], dsu: &mut Dsu, is_dc: bool) {
        for rlist in self.collect_sorted_run_components(run_indices, dsu) {
            let anchor_way = self.lines[self.runs[rlist[0]].line_idx].osm_id;
            let anchor_run = self.runs[rlist[0]].run_idx;
            let cid = alloc_synthetic_id(
                &mut self.used_ids,
                SyntheticIdTag::SyntheticCircuit,
                'W',
                anchor_way,
                anchor_run as i64,
            );
            self.emit_synthetic_circuit(
                rlist,
                true,
                SyntheticCircuitSpec {
                    cid,
                    kind: SolvedCircuitKind::SyntheticCircuit,
                    is_dc,
                    non_bridging_reason: None,
                    substation_idx: None,
                    bus_index: None,
                    bus_count: None,
                },
            );
        }
    }

    /// Pass 4c: Synthesize unmapped non-bridging (`normally_open=yes` or
    /// `transmission_system=switchable`) bulk AC ways as `SyntheticCircuit`s
    /// so they emit `OpenTie` boundary edges and appear under `Not connected`.
    pub(super) fn synthesize_open_circuits(&mut self) {
        let open_line_indices: Vec<usize> = (0..self.lines.len())
            .filter(|&li| {
                let l = &self.lines[li];
                l.is_non_bridging()
                    && !l.is_dc()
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
            let cid = alloc_synthetic_id(
                &mut self.used_ids,
                SyntheticIdTag::OpenCircuit,
                'W',
                anchor_way,
                0,
            );
            let reason = llist
                .iter()
                .filter_map(|&li| self.lines[li].non_bridging_reason)
                .min()
                .or(Some(NonBridgingReason::TaggedOpen));
            self.emit_synthetic_circuit(
                llist,
                false,
                SyntheticCircuitSpec {
                    cid,
                    kind: SolvedCircuitKind::SyntheticCircuit,
                    is_dc: false,
                    non_bridging_reason: reason,
                    substation_idx: None,
                    bus_index: None,
                    bus_count: None,
                },
            );
        }
    }

    /// Pass 5: Record orthogonal substation provenance (`SolvedSubstation`),
    /// ensure all incident circuits (including mapped circuits touching via `way_ends`)
    /// carry `'S'` members for Full/Fast Stage 2 parity, and synthesize coarse
    /// substation buses (`synthetic_bus_coarse`) + endpoint edges.
    pub(super) fn synthesize_coarse_substation_buses(&mut self) {
        for sidx in 0..self.substations.len() {
            let sub = &self.substations[sidx];
            let sub_key = (sub.osm_type, sub.osm_id);
            let sub_role = sub.role;
            let sub_detail = sub.detail;
            let sub_note = sub.note;

            let mut incident_cids: Vec<i64> = Vec::new();
            let mut cid_to_end_nodes: HashMap<i64, Vec<i64>> = HashMap::new();
            for &(wid, is_start) in &sub.way_ends {
                if let Some(&li) = self.way_to_idx.get(&wid) {
                    let end_nids = way_end_nodes(&self.lines[li].nodes, is_start);
                    for cid in self.circuits_at_way_end(li, is_start) {
                        if self.circuit_id_to_idx.get(&cid).is_some_and(|&ci| {
                            let c = &self.circuits[ci];
                            c.kind.is_internal_path()
                                && c.substation_osm_type.zip(c.substation_osm_id) != Some(sub_key)
                        }) {
                            continue;
                        }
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
            if sub_detail == SubstationDetail::Detailed
                && sub_role != SubstationRole::Transition
                && let Some(sub_runs) = self.sub_internal_runs.get(&sub_key)
            {
                for &ri in sub_runs {
                    if let Some(cid) = self.runs[ri].circuit_id {
                        incident_cids.push(cid);
                    }
                }
            }
            incident_cids.sort_unstable();
            incident_cids.dedup();

            // Ensure every incident circuit (including mapped circuits touching via
            // `way_ends` without explicit OSM `role=substation`) has an `'S'` member
            // so `power_solved_circuit_member` is the single source of truth for both
            // Full Stage 2 and Fast Stage 2 (and Stage 1 delta never wipes memberships).
            for &cid in &incident_cids {
                self.push_sub_member(cid, sub_key);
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

            if sub_role == SubstationRole::Transition
                || sub_detail == SubstationDetail::Detailed
                || (sub_role == SubstationRole::Converter && sub_detail == SubstationDetail::Coarse)
            {
                self.solved_substations.push(SolvedSubstation {
                    osm_type: sub_key.0,
                    osm_id: sub_key.1,
                    role: sub_role,
                    detail: sub_detail,
                    note: sub_note,
                });
                continue;
            }

            // Standard · Coarse substation
            let coarse_runs = self
                .sub_internal_runs
                .get(&sub_key)
                .cloned()
                .unwrap_or_default();

            if (ac_incident_cids.len() + coarse_runs.len()) >= 2
                && has_freq_conflict_iter(
                    ac_incident_cids
                        .iter()
                        .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                        .map(|&ci| self.circuits[ci].freq)
                        .chain(
                            coarse_runs
                                .iter()
                                .map(|&ridx| self.lines[self.runs[ridx].line_idx].freq),
                        ),
                )
            {
                self.freq_blocked_subs += 1;
                self.solved_substations.push(SolvedSubstation {
                    osm_type: sub_key.0,
                    osm_id: sub_key.1,
                    role: SubstationRole::Standard,
                    detail: SubstationDetail::Coarse,
                    note: Some(SubstationSolverNote::FrequencyConflict),
                });
                // Emit any covered internal runs cleanly as `SyntheticCircuit`s instead
                // of leaving them orphaned with `circuit_id = None`.
                if !coarse_runs.is_empty() {
                    for rlist in self.group_runs_by_shared_nodes(&coarse_runs) {
                        let anchor_way = self.lines[self.runs[rlist[0]].line_idx].osm_id;
                        let anchor_run = self.runs[rlist[0]].run_idx;
                        let cid = alloc_synthetic_id(
                            &mut self.used_ids,
                            SyntheticIdTag::SyntheticCircuit,
                            'W',
                            anchor_way,
                            anchor_run as i64,
                        );
                        self.emit_synthetic_circuit(
                            rlist,
                            true,
                            SyntheticCircuitSpec {
                                cid,
                                kind: SolvedCircuitKind::SyntheticCircuit,
                                is_dc: false,
                                non_bridging_reason: None,
                                substation_idx: None,
                                bus_index: None,
                                bus_count: None,
                            },
                        );
                        self.push_sub_member(cid, sub_key);
                        ac_incident_cids.push(cid);
                    }
                    ac_incident_cids.sort_unstable();
                    ac_incident_cids.dedup();
                }
                self.emit_frequency_barrier_edges(
                    &ac_incident_cids,
                    Some(sub_key.0),
                    sub_key.1,
                    12,
                );
                continue;
            }

            self.solved_substations.push(SolvedSubstation {
                osm_type: sub_key.0,
                osm_id: sub_key.1,
                role: SubstationRole::Standard,
                detail: SubstationDetail::Coarse,
                note: None,
            });

            if ac_incident_cids.is_empty() && coarse_runs.is_empty() {
                continue;
            }

            let bus_cid = alloc_synthetic_id(
                &mut self.used_ids,
                SyntheticIdTag::CoarseBus,
                sub_key.0,
                sub_key.1,
                0,
            );
            let (eff_freq, _) = merge_freq(
                ac_incident_cids
                    .iter()
                    .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                    .map(|&ci| self.circuits[ci].freq)
                    .chain(
                        coarse_runs
                            .iter()
                            .map(|&ridx| self.lines[self.runs[ridx].line_idx].freq),
                    ),
            );
            let sub = &self.substations[sidx];
            let coarse_voltages: Vec<i32> = ac_incident_cids
                .iter()
                .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                .flat_map(|&ci| {
                    let c = &self.circuits[ci];
                    if !c.voltages.is_empty() {
                        c.voltages.clone()
                    } else {
                        c.max_voltage.into_iter().collect()
                    }
                })
                .chain(coarse_runs.iter().flat_map(|&ridx| {
                    let l = &self.lines[self.runs[ridx].line_idx];
                    if !l.voltages.is_empty() {
                        l.voltages.clone()
                    } else {
                        l.max_voltage.into_iter().collect()
                    }
                }))
                .collect();
            let max_voltage = sub
                .max_voltage
                .or_else(|| coarse_voltages.iter().copied().max());
            let mut voltages = collect_distinct_voltages(sub.voltages.iter().copied()).1;
            if voltages.is_empty() {
                voltages = collect_distinct_voltages(coarse_voltages).1;
            }
            if voltages.is_empty()
                && let Some(v) = max_voltage.filter(|&v| v > 0)
            {
                voltages.push(v);
            }

            let mut coarse_way_ids: Vec<i64> = Vec::new();
            let mut coarse_length_km = 0.0;
            for &ridx in &coarse_runs {
                self.runs[ridx].circuit_id = Some(bus_cid);
                let r = &self.runs[ridx];
                let l = &self.lines[r.line_idx];
                coarse_way_ids.push(l.osm_id);
                coarse_length_km +=
                    run_length_km(self.lines, &self.runs, &self.line_run_range, ridx);
                for &nid in &l.nodes[r.start..r.end] {
                    if !self.crossing_nodes.contains(&nid) {
                        self.coarse_sub_terminal_buses
                            .entry(nid)
                            .or_default()
                            .push(bus_cid);
                    }
                }
            }
            coarse_way_ids.sort_unstable();
            coarse_way_ids.dedup();

            let sub = &self.substations[sidx];
            self.push_circuit(
                SolvedCircuit {
                    circuit_id: bus_cid,
                    kind: SolvedCircuitKind::InternalPathCoarse,
                    non_bridging_reason: None,
                    non_bridging_via_node_id: None,
                    substation_osm_type: Some(sub.osm_type),
                    substation_osm_id: Some(sub.osm_id),
                    bus_index: Some(1),
                    bus_count: Some(1),
                    max_voltage,
                    voltages,
                    freq: eff_freq,
                    frequency_raw: None,
                    length_km: (coarse_length_km * 10.0).round() / 10.0,
                    effective_km: 0.0,
                    lat: sub.lat,
                    lon: sub.lon,
                    bbox: sub.bbox,
                    substation_names: sub
                        .name
                        .clone()
                        .filter(|n| !n.is_empty())
                        .into_iter()
                        .collect(),
                    anchor_osm_id: sub.osm_id,
                    anchor_is_split: false,
                    way_ids: coarse_way_ids,
                    notes: Vec::new(),
                },
                coarse_runs,
            );
            self.push_sub_member(bus_cid, sub_key);

            for &other_cid in &ac_incident_cids {
                let mut end_nids = cid_to_end_nodes.remove(&other_cid).unwrap_or_default();
                end_nids.sort_unstable();
                end_nids.dedup();
                if end_nids.is_empty() {
                    self.push_edge(
                        bus_cid,
                        other_cid,
                        CircuitLinkKind::SubstationEndpoint,
                        Some(sub_key.0),
                        sub_key.1,
                    );
                } else {
                    for nid in end_nids {
                        self.push_edge(
                            bus_cid,
                            other_cid,
                            CircuitLinkKind::SubstationEndpoint,
                            Some('N'),
                            nid,
                        );
                    }
                }
            }
            let mut members_set: HashSet<i64> = ac_incident_cids.iter().copied().collect();
            members_set.insert(bus_cid);
            self.coarse_bus_members.insert(bus_cid, members_set);

            let sub_way_ends = self.substations[sidx].way_ends.clone();
            for (wid, is_start) in sub_way_ends {
                if let Some(&li) = self.way_to_idx.get(&wid) {
                    if self.lines[li].is_dc() || self.lines[li].is_non_bridging() {
                        continue;
                    }
                    for nid in way_end_nodes(&self.lines[li].nodes, is_start) {
                        self.coarse_sub_terminal_buses
                            .entry(nid)
                            .or_default()
                            .push(bus_cid);
                    }
                }
            }
        }
    }
}
