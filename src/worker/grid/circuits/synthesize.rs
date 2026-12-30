use std::collections::{HashMap, HashSet};

use super::super::seeds::{CORE_MIN_VOLTAGE, Dsu, LineFreq};
use super::{
    AnomalyKind, BarrierKind, BoundarySplit, CircuitAnomaly, CircuitLinkKind, NonBridgingReason,
    SolvedCircuit, SolvedCircuitKind, SolvedCircuitMember, SolvedSubstation, Stage1Ctx, SubKey,
    SubstationBoundarySpan, SubstationDetail, SubstationRole, SubstationSolverNote, WayRun,
    alloc_synthetic_id, format_voltage_pretty, format_voltages_pretty, has_freq_conflict_iter,
    has_voltage_mismatch, merge_bbox, merge_freq, push_line_voltages, run_length_km, way_end_nodes,
};

struct OpenRun {
    start: usize,
    geom_start: usize,
    sub: Option<SubKey>,
    bnds: Vec<BoundarySplit>,
}

/// Shared descriptor for assembling a synthetic circuit from a sorted list of runs.
struct SyntheticCircuitSpec {
    cid: i64,
    kind: SolvedCircuitKind,
    is_dc: bool,
    non_bridging: bool,
    non_bridging_reason: Option<NonBridgingReason>,
    substation_idx: Option<usize>,
    bus_index: Option<i32>,
    bus_count: Option<i32>,
    extra_anomalies: Vec<CircuitAnomaly>,
}

impl Stage1Ctx<'_> {
    /// Pass 2: Split unmapped AC and DC ways at interior blocked nodes (and at
    /// `Detailed` substation boundaries for unsplit lines carrying internal
    /// substation topology) into runs, and index substation terminal nodes.
    pub(super) fn split_unmapped_ways(&mut self) {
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

            let node_sub_at = |pos: usize| -> Option<SubKey> {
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

            let run_range_start = self.runs.len();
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
                                // Adjacent detailed substation spans on the same unsplit way:
                                // close `sub_a` at `pos - 1` (not overlapping into `sub_b`) and
                                // record boundary split anomalies on both runs at `pos`.
                                open.bnds.push((nid, sub_a));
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
                                    bnds: vec![(nid, sub_b)],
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
                    for &(bnid, _) in &bnds {
                        self.boundary_split_nodes.insert(bnid);
                    }
                    self.run_boundary_splits.insert(global_idx, bnds);
                }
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

    /// Shared builder for `SyntheticBusFine`, `SyntheticCircuit` (AC & DC) from a sorted
    /// non-empty list of global run indices.
    fn emit_synthetic_circuit_from_runs(&mut self, rlist: Vec<usize>, spec: SyntheticCircuitSpec) {
        let anchor_li = self.runs[rlist[0]].line_idx;
        let anchor_way = self.lines[anchor_li].osm_id;
        let anchor_is_split =
            (self.line_run_range[anchor_li].1 - self.line_run_range[anchor_li].0) > 1;

        let sub_ref = spec.substation_idx.map(|sidx| &self.substations[sidx]);
        let mut length_km = 0.0;
        let mut max_voltage: Option<i32> = None;
        let mut comp_voltages = Vec::new();
        let mut bbox: Option<[f64; 4]> = sub_ref.map(|s| s.bbox);
        let mut lat_sum = 0.0;
        let mut lon_sum = 0.0;
        let mut way_ids_set = Vec::with_capacity(rlist.len());
        let mut freqs = Vec::with_capacity(rlist.len());
        let mut freq_raw: Option<String> = None;
        let mut touched_sub_indices = Vec::new();
        let mut anomalies = spec.extra_anomalies;
        let mut seen_anom_nodes: HashSet<i64> = anomalies.iter().map(|a| a.node_id).collect();

        for &ridx in &rlist {
            self.runs[ridx].circuit_id = Some(spec.cid);
            let li = self.runs[ridx].line_idx;
            let l = &self.lines[li];
            length_km += run_length_km(self.lines, &self.runs, &self.line_run_range, ridx);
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
            if let Some(bnds) = self.run_boundary_splits.get(&ridx) {
                for &(bnid, sub_key) in bnds {
                    if sub_ref.is_none()
                        && let Some(&sidx) = self.sub_by_key.get(&sub_key)
                    {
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
        anomalies.sort_unstable_by_key(|a| a.node_id);

        let (sub_names, lat, lon, eff_max_voltage, voltage_pretty) = if let Some(sub) = sub_ref {
            self.members.push(SolvedCircuitMember {
                circuit_id: spec.cid,
                member_kind: 'S',
                osm_type: sub.osm_type,
                osm_id: sub.osm_id,
                part_idx: -1,
            });
            let eff_max_v = max_voltage.or(sub.max_voltage);
            let vp = format_voltages_pretty(comp_voltages)
                .or_else(|| sub.voltage_pretty.clone())
                .or_else(|| eff_max_v.map(format_voltage_pretty));
            (
                sub.name.clone().into_iter().collect(),
                sub.lat,
                sub.lon,
                eff_max_v,
                vp,
            )
        } else {
            touched_sub_indices.sort_unstable();
            touched_sub_indices.dedup();
            let mut names = Vec::new();
            for sidx in &touched_sub_indices {
                let s = &self.substations[*sidx];
                if let Some(ref name) = s.name
                    && !name.is_empty()
                    && !names.contains(name)
                {
                    names.push(name.clone());
                }
                self.members.push(SolvedCircuitMember {
                    circuit_id: spec.cid,
                    member_kind: 'S',
                    osm_type: s.osm_type,
                    osm_id: s.osm_id,
                    part_idx: -1,
                });
            }
            names.sort();
            let vp = format_voltages_pretty(comp_voltages)
                .or_else(|| max_voltage.map(format_voltage_pretty));
            (
                names,
                lat_sum / rlist.len() as f64,
                lon_sum / rlist.len() as f64,
                max_voltage,
                vp,
            )
        };

        let (eff_freq, eff_freq_raw) = if spec.is_dc {
            (LineFreq::Dc, Some("0".to_owned()))
        } else {
            (merge_freq(freqs).0, freq_raw)
        };

        self.push_circuit(
            SolvedCircuit {
                circuit_id: spec.cid,
                kind: spec.kind,
                non_bridging: spec.non_bridging,
                non_bridging_reason: spec.non_bridging_reason,
                non_bridging_via_node_id: None,
                substation_osm_type: sub_ref.map(|s| s.osm_type),
                substation_osm_id: sub_ref.map(|s| s.osm_id),
                bus_index: spec.bus_index,
                bus_count: spec.bus_count,
                max_voltage: eff_max_voltage,
                voltage_pretty,
                freq: eff_freq,
                frequency_raw: eff_freq_raw,
                is_dc: spec.is_dc,
                length_km: (length_km * 10.0).round() / 10.0,
                effective_km: 0.0,
                lat,
                lon,
                bbox: bbox.unwrap_or([lon, lat, lon, lat]),
                substation_names: sub_names,
                anchor_osm_id: anchor_way,
                anchor_is_split,
                way_ids: way_ids_set,
                anomalies,
            },
            rlist,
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
            for (bus_pos, (_island_max_v, anchor_way, anchor_run, rlist)) in
                island_list.into_iter().enumerate()
            {
                let cid = alloc_synthetic_id(
                    &mut self.used_ids,
                    2,
                    sub_key.0,
                    sub_key.1 ^ anchor_way.rotate_left(13),
                    anchor_run as i64,
                );
                self.emit_synthetic_circuit_from_runs(
                    rlist,
                    SyntheticCircuitSpec {
                        cid,
                        kind: SolvedCircuitKind::SyntheticBusFine,
                        is_dc: false,
                        non_bridging: false,
                        non_bridging_reason: None,
                        substation_idx: Some(sidx),
                        bus_index: Some((bus_pos + 1) as i32),
                        bus_count: Some(bus_count),
                        extra_anomalies: Vec::new(),
                    },
                );
            }
        }
    }

    /// Pass 4: Synthesize inter-substation circuits (`synthetic_circuit`) over
    /// unmapped external runs, recording internal anomalies for weighted min-cut.
    pub(super) fn synthesize_inter_substation_circuits(&mut self) {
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
            let anchor_way = self.lines[self.runs[rlist[0]].line_idx].osm_id;
            let anchor_run = self.runs[rlist[0]].run_idx;
            let cid = alloc_synthetic_id(&mut self.used_ids, 1, 'W', anchor_way, anchor_run as i64);
            let extra_anomalies = anomalies_by_root.remove(&root).unwrap_or_default();
            self.emit_synthetic_circuit_from_runs(
                rlist,
                SyntheticCircuitSpec {
                    cid,
                    kind: SolvedCircuitKind::SyntheticCircuit,
                    is_dc: false,
                    non_bridging: false,
                    non_bridging_reason: None,
                    substation_idx: None,
                    bus_index: None,
                    bus_count: None,
                    extra_anomalies,
                },
            );
        }
    }

    /// Pass 4b: Synthesize unmapped bulk DC circuits (`synthetic_circuit`, `is_dc = true`)
    /// so HVDC corridors are first-class Stage 1 graph nodes.
    pub(super) fn synthesize_dc_circuits(&mut self) {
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
            let anchor_way = self.lines[self.runs[rlist[0]].line_idx].osm_id;
            let anchor_run = self.runs[rlist[0]].run_idx;
            let cid = alloc_synthetic_id(&mut self.used_ids, 1, 'W', anchor_way, anchor_run as i64);
            self.emit_synthetic_circuit_from_runs(
                rlist,
                SyntheticCircuitSpec {
                    cid,
                    kind: SolvedCircuitKind::SyntheticCircuit,
                    is_dc: true,
                    non_bridging: false,
                    non_bridging_reason: None,
                    substation_idx: None,
                    bus_index: None,
                    bus_count: None,
                    extra_anomalies: Vec::new(),
                },
            );
        }
    }

    /// Pass 4c: Synthesize unmapped non-bridging (`normally_open=yes` or
    /// `transmission_system=switchable`) bulk AC ways as
    /// `SyntheticCircuit { non_bridging: true, non_bridging_reason }`
    /// so they emit `OpenTie` boundary edges and appear under `Not connected` in
    /// Substation Connectivity just like mapped non-bridging circuits.
    pub(super) fn synthesize_open_circuits(&mut self) {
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
                max_voltage = max_voltage.max(l.max_voltage);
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
            self.push_circuit(
                SolvedCircuit {
                    circuit_id: cid,
                    kind: SolvedCircuitKind::SyntheticCircuit,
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
                    anomalies: Vec::new(),
                },
                Vec::new(),
            );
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

        let kind = if voltage_mismatch {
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

    /// Pass 5: Record orthogonal substation provenance (`SolvedSubstation`) and
    /// synthesize coarse substation buses (`synthetic_bus_coarse`) + endpoint edges.
    pub(super) fn synthesize_coarse_substation_buses(&mut self) {
        for sidx in 0..self.substations.len() {
            let sub = &self.substations[sidx];
            let sub_key = (sub.osm_type, sub.osm_id);

            let mut incident_cids: Vec<i64> = Vec::new();
            let mut cid_to_end_nodes: HashMap<i64, Vec<i64>> = HashMap::new();
            for &(wid, is_start) in &sub.way_ends {
                if let Some(&li) = self.way_to_idx.get(&wid) {
                    let end_nids = way_end_nodes(&self.lines[li].nodes, is_start);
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

            let mut ac_incident_cids: Vec<i64> = incident_cids
                .iter()
                .copied()
                .filter(|cid| {
                    self.circuit_id_to_idx
                        .get(cid)
                        .is_some_and(|&ci| self.circuits[ci].is_active_ac())
                })
                .collect();

            // Transition stations are passive overhead↔cable pass-throughs for both
            // AC and DC — never spatially bus separate circuits together, but still
            // record incident AC circuits so Stage 2 projects their grid membership.
            if sub.role == SubstationRole::Transition {
                self.solved_substations.push(SolvedSubstation {
                    osm_type: sub.osm_type,
                    osm_id: sub.osm_id,
                    role: SubstationRole::Transition,
                    detail: sub.detail,
                    note: sub.note,
                });
                if !ac_incident_cids.is_empty() {
                    self.substation_incident_circuits
                        .insert(sub_key, ac_incident_cids);
                }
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
                    note: sub.note,
                });
                continue;
            }

            if sub.detail == SubstationDetail::Detailed {
                self.solved_substations.push(SolvedSubstation {
                    osm_type: sub.osm_type,
                    osm_id: sub.osm_id,
                    role: sub.role,
                    detail: SubstationDetail::Detailed,
                    note: sub.note,
                });
                if !ac_incident_cids.is_empty() {
                    self.substation_incident_circuits
                        .insert(sub_key, ac_incident_cids);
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
                self.emit_frequency_barrier_edges(
                    &ac_incident_cids,
                    Some(sub.osm_type),
                    sub.osm_id,
                    12,
                );
                continue;
            }

            self.solved_substations.push(SolvedSubstation {
                osm_type: sub.osm_type,
                osm_id: sub.osm_id,
                role: SubstationRole::Standard,
                detail: SubstationDetail::Coarse,
                note: None,
            });

            let coarse_runs = self
                .sub_internal_runs
                .get(&sub_key)
                .cloned()
                .unwrap_or_default();
            if ac_incident_cids.is_empty() && coarse_runs.is_empty() {
                continue;
            }

            let bus_cid = alloc_synthetic_id(&mut self.used_ids, 3, sub.osm_type, sub.osm_id, 0);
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
            let max_voltage = sub.max_voltage.or_else(|| {
                ac_incident_cids
                    .iter()
                    .filter_map(|cid| self.circuit_id_to_idx.get(cid))
                    .filter_map(|&ci| self.circuits[ci].max_voltage)
                    .chain(
                        coarse_runs
                            .iter()
                            .filter_map(|&ridx| self.lines[self.runs[ridx].line_idx].max_voltage),
                    )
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
                            .filter_map(|&ci| self.circuits[ci].max_voltage)
                            .chain(coarse_runs.iter().filter_map(|&ridx| {
                                self.lines[self.runs[ridx].line_idx].max_voltage
                            })),
                    )
                })
                .or_else(|| max_voltage.map(format_voltage_pretty));

            // Absorb any covered internal runs into the coarse bus. Note: `'L'` member
            // rows are emitted centrally in `finish()` (for unsplit ways) and Stage 2
            // `build_split_way_parts` (for split ways), avoiding duplicate or mismatched
            // `part_idx` rows.
            let mut coarse_way_ids: Vec<i64> = Vec::new();
            let mut coarse_length_km = 0.0;
            for &ridx in &coarse_runs {
                self.runs[ridx].circuit_id = Some(bus_cid);
                let r = &self.runs[ridx];
                let li = r.line_idx;
                let l = &self.lines[li];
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
                    kind: SolvedCircuitKind::SyntheticBusCoarse,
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
                    length_km: (coarse_length_km * 10.0).round() / 10.0,
                    effective_km: 0.0,
                    lat: sub.lat,
                    lon: sub.lon,
                    bbox: sub.bbox,
                    substation_names: sub.name.clone().into_iter().collect(),
                    anchor_osm_id: sub.osm_id,
                    anchor_is_split: false,
                    way_ids: coarse_way_ids,
                    anomalies: Vec::new(),
                },
                coarse_runs,
            );
            self.members.push(SolvedCircuitMember {
                circuit_id: bus_cid,
                member_kind: 'S',
                osm_type: sub_key.0,
                osm_id: sub_key.1,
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
                        Some(sub_key.0),
                        sub_key.1,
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

            let sub_way_ends = self.substations[sidx].way_ends.clone();
            for (wid, is_start) in sub_way_ends {
                if let Some(&li) = self.way_to_idx.get(&wid) {
                    if self.lines[li].is_dc || self.lines[li].is_non_bridging() {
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
            ac_incident_cids.push(bus_cid);

            self.substation_incident_circuits
                .insert(sub_key, ac_incident_cids);
        }
    }
}
