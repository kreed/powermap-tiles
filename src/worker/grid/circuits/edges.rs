use std::collections::{HashMap, HashSet};

use super::{
    BarrierKind, CircuitLinkKind, SolvedCircuitKind, Stage1Ctx, SubstationDetail, SubstationRole,
    has_freq_conflict_iter, has_voltage_mismatch,
};

/// Shared per-node circuit incidence index built once and consumed by both
/// Pass 6 (conducting shared-node edges) and Pass 7 (converter / tie boundary edges).
struct NodeIncidence {
    /// Non-blocked AC circuit incidences `(circuit_id, line_idx, is_multi_mapped)`.
    ac_conducting: HashMap<i64, Vec<(i64, usize, bool)>>,
    /// Non-DC-blocked DC circuit incidences.
    dc_conducting: HashMap<i64, Vec<i64>>,
    /// Active AC circuits touching explicit barrier nodes.
    barrier_ac: HashMap<i64, Vec<i64>>,
    /// Active DC circuits touching explicit barrier nodes.
    barrier_dc: HashMap<i64, Vec<i64>>,
    /// Non-bridging AC circuits (mapped or synthetic) at non-crossing nodes.
    open_ac: HashMap<i64, Vec<i64>>,
}

impl Stage1Ctx<'_> {
    /// Collect all active mapped (AC and/or DC) or unmapped-run circuit IDs at a
    /// way's terminal end(s). Independently checks AC and DC mapped sets so
    /// co-routed hybrid AC/DC pylons expose both circuits.
    pub(super) fn circuits_at_way_end(&self, line_idx: usize, is_start: Option<bool>) -> Vec<i64> {
        let mut out = Vec::new();
        if !self.line_active_mapped[line_idx].is_empty() {
            out.extend(self.line_active_mapped[line_idx].iter().copied());
        }
        if !self.line_active_dc_mapped[line_idx].is_empty() {
            out.extend(self.line_active_dc_mapped[line_idx].iter().copied());
        }
        if !out.is_empty() || self.line_has_open_mapped[line_idx] {
            return out;
        }
        let (rs, re) = self.line_run_range[line_idx];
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

    fn build_node_incidence(&self) -> NodeIncidence {
        let mut ac_conducting: HashMap<i64, Vec<(i64, usize, bool)>> = HashMap::new();
        let mut dc_conducting: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut barrier_ac: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut barrier_dc: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut open_ac: HashMap<i64, Vec<i64>> = HashMap::new();

        for (li, l) in self.lines.iter().enumerate() {
            let has_mapped_ac = !self.line_active_mapped[li].is_empty();
            let has_mapped_dc = !self.line_active_dc_mapped[li].is_empty();
            let has_open_ac = !self.line_open_ac[li].is_empty();

            if has_mapped_ac {
                let is_multi = self.line_is_multi_mapped[li];
                for &nid in &l.nodes {
                    if self.crossing_nodes.contains(&nid) {
                        continue;
                    }
                    if self.blocked_nodes.contains_key(&nid) {
                        barrier_ac
                            .entry(nid)
                            .or_default()
                            .extend(self.line_active_mapped[li].iter().copied());
                    } else {
                        let entry = ac_conducting.entry(nid).or_default();
                        for &cid in &self.line_active_mapped[li] {
                            entry.push((cid, li, is_multi));
                        }
                    }
                }
            }
            if has_mapped_dc {
                for &nid in &l.nodes {
                    if self.crossing_nodes.contains(&nid) {
                        continue;
                    }
                    let bkind = self.blocked_nodes.get(&nid);
                    if bkind.is_some() {
                        barrier_dc
                            .entry(nid)
                            .or_default()
                            .extend(self.line_active_dc_mapped[li].iter().copied());
                    }
                    if !bkind.is_some_and(|bk| !matches!(bk, BarrierKind::OpaqueConverterYard)) {
                        dc_conducting
                            .entry(nid)
                            .or_default()
                            .extend(self.line_active_dc_mapped[li].iter().copied());
                    }
                }
            }
            if has_open_ac {
                for &nid in &l.nodes {
                    if self.crossing_nodes.contains(&nid) {
                        continue;
                    }
                    open_ac
                        .entry(nid)
                        .or_default()
                        .extend(self.line_open_ac[li].iter().copied());
                }
            }

            if !has_mapped_ac && !has_mapped_dc && !self.line_has_open_mapped[li] {
                let (rs, re) = self.line_run_range[li];
                for r in &self.runs[rs..re] {
                    let Some(cid) = r.circuit_id else {
                        continue;
                    };
                    if l.is_dc {
                        for &nid in &l.nodes[r.start..r.end] {
                            if !self.crossing_nodes.contains(&nid) {
                                dc_conducting.entry(nid).or_default().push(cid);
                            }
                        }
                        if r.start > 0
                            && let Some(&bnid) = l.nodes.get(r.start - 1)
                            && self.blocked_nodes.contains_key(&bnid)
                        {
                            barrier_dc.entry(bnid).or_default().push(cid);
                        }
                        if r.end < l.nodes.len()
                            && let Some(&bnid) = l.nodes.get(r.end)
                            && self.blocked_nodes.contains_key(&bnid)
                        {
                            barrier_dc.entry(bnid).or_default().push(cid);
                        }
                    } else {
                        for &nid in &l.nodes[r.start..r.end] {
                            // Never let `crossing_nodes` suppress an edge at a synthetic
                            // boundary split vertex connecting the exterior and interior runs.
                            if !self.crossing_nodes.contains(&nid)
                                || self.boundary_split_nodes.contains(&nid)
                            {
                                ac_conducting.entry(nid).or_default().push((cid, li, false));
                            }
                        }
                        if r.start > 0
                            && let Some(&bnid) = l.nodes.get(r.start - 1)
                            && self.blocked_nodes.contains_key(&bnid)
                        {
                            barrier_ac.entry(bnid).or_default().push(cid);
                        }
                        if r.end < l.nodes.len()
                            && let Some(&bnid) = l.nodes.get(r.end)
                            && self.blocked_nodes.contains_key(&bnid)
                        {
                            barrier_ac.entry(bnid).or_default().push(cid);
                        }
                    }
                }
            }
        }

        NodeIncidence {
            ac_conducting,
            dc_conducting,
            barrier_ac,
            barrier_dc,
            open_ac,
        }
    }

    /// Passes 6 & 7: Emit weighted conducting shared-node edges and non-synchronous
    /// boundary edges (`dc_converter`, `async_tie`, `open_tie`, `frequency_barrier`)
    /// from one shared node incidence pass.
    pub(super) fn emit_edges(&mut self) {
        let incidence = self.build_node_incidence();
        self.emit_shared_node_edges(&incidence);
        self.emit_converter_and_tie_edges(&incidence);
    }

    fn emit_shared_node_edges(&mut self, incidence: &NodeIncidence) {
        let mut node_list: Vec<i64> = incidence.ac_conducting.keys().copied().collect();
        node_list.sort_unstable();

        for nid in node_list {
            let mut inc = incidence.ac_conducting[&nid].clone();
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
                self.emit_frequency_barrier_edges(&distinct_cids, Some('N'), nid, 12);
                continue;
            }

            let (link_kind, weight) = self.classify_shared_node_edge(&inc, &distinct_cids);
            let hub = distinct_cids[0];
            for &other in &distinct_cids[1..] {
                self.push_edge(hub, other, link_kind, Some('N'), nid, weight);
            }
        }

        // DC-to-DC shared nodes (never mix with AC).
        let mut dc_node_list: Vec<i64> = incidence.dc_conducting.keys().copied().collect();
        dc_node_list.sort_unstable();
        for nid in dc_node_list {
            let mut cids = incidence.dc_conducting[&nid].clone();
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

    fn emit_converter_and_tie_edges(&mut self, incidence: &NodeIncidence) {
        // 1. Explicit barrier nodes (`power=converter`, open `switch`, `jumper=no`).
        let mut barrier_nodes: Vec<(i64, BarrierKind)> = self
            .blocked_nodes
            .iter()
            .filter(|(_, bk)| !matches!(bk, BarrierKind::OpaqueConverterYard))
            .map(|(&nid, &bk)| (nid, bk))
            .collect();
        barrier_nodes.sort_unstable_by_key(|(nid, _)| *nid);

        // Track DC circuits that already received an exact node-level `DcConverter` edge
        // so `Detailed` converter yards don't also emit a redundant polygon-level Cartesian
        // product against every unrelated AC bus inside the same yard.
        let mut dc_has_node_converter_edge: HashSet<i64> = HashSet::new();

        for (nid, bkind) in barrier_nodes {
            let mut ac = incidence.barrier_ac.get(&nid).cloned().unwrap_or_default();
            ac.sort_unstable();
            ac.dedup();
            let mut dc = incidence.barrier_dc.get(&nid).cloned().unwrap_or_default();
            dc.sort_unstable();
            dc.dedup();

            match bkind {
                BarrierKind::Converter => {
                    if !dc.is_empty() && !ac.is_empty() {
                        for &d_cid in &dc {
                            dc_has_node_converter_edge.insert(d_cid);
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
                    } else if dc.is_empty() && ac.len() >= 2 {
                        // Back-to-back HVDC converter or VFT node between AC circuits/buses.
                        self.emit_pairwise_edges(
                            &ac,
                            CircuitLinkKind::AsyncTie,
                            Some('N'),
                            nid,
                            0,
                            12,
                        );
                    }
                }
                BarrierKind::Switch | BarrierKind::JumperNo => {
                    if ac.len() >= 2 {
                        self.emit_pairwise_edges(
                            &ac,
                            CircuitLinkKind::OpenTie,
                            Some('N'),
                            nid,
                            0,
                            8,
                        );
                    }
                }
                BarrierKind::OpaqueConverterYard => {}
            }
        }

        // 2. Converter substations (`SubstationRole::Converter`):
        //    - `Coarse` converters: link all touching DC circuits to all touching AC
        //      circuits (`dc_converter`), or emit `async_tie` across back-to-back yards
        //      with no DC lines.
        //    - `Detailed` converters: only fall back to polygon-level `dc_converter` for
        //      DC circuits that did NOT already get an exact node-level `DcConverter` edge.
        for sidx in 0..self.substations.len() {
            let sub = &self.substations[sidx];
            if sub.role != SubstationRole::Converter {
                continue;
            }
            let sub_key = (sub.osm_type, sub.osm_id);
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
            if let Some(sub_runs) = self.sub_internal_runs.get(&sub_key) {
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
                    if !is_coarse && dc_has_node_converter_edge.contains(&d_cid) {
                        continue;
                    }
                    for &a_cid in &ac {
                        self.push_edge(
                            d_cid,
                            a_cid,
                            CircuitLinkKind::DcConverter,
                            Some(sub_key.0),
                            sub_key.1,
                            0,
                        );
                    }
                }
            } else if is_coarse && dc.is_empty() && ac.len() >= 2 {
                self.emit_pairwise_edges(
                    &ac,
                    CircuitLinkKind::AsyncTie,
                    Some(sub_key.0),
                    sub_key.1,
                    0,
                    12,
                );
            }
        }

        // 3. Normally-open AC circuits (mapped OR synthetic) touching active AC
        //    circuits/buses: emit `open_tie` edges so open AC ties are visible.
        let mut open_nodes: Vec<i64> = incidence.open_ac.keys().copied().collect();
        open_nodes.sort_unstable();
        for nid in open_nodes {
            let mut ac: Vec<i64> = Vec::new();
            if let Some(inc) = incidence.ac_conducting.get(&nid) {
                ac.extend(inc.iter().map(|&(cid, _, _)| cid));
            }
            if let Some(inc) = incidence.barrier_ac.get(&nid) {
                ac.extend(inc.iter().copied());
            }
            if ac.is_empty() {
                continue;
            }
            ac.sort_unstable();
            ac.dedup();
            let mut open_cids = incidence.open_ac[&nid].clone();
            open_cids.sort_unstable();
            open_cids.dedup();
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
                if let Some(inc) = incidence.ac_conducting.get(&nid) {
                    touched.extend(inc.iter().map(|&(cid, _, _)| cid));
                }
                if let Some(inc) = incidence.barrier_ac.get(&nid) {
                    touched.extend(inc.iter().copied());
                }
            }
            touched.sort_unstable();
            touched.dedup();
            if touched.len() >= 2 {
                self.emit_pairwise_edges(
                    &touched,
                    CircuitLinkKind::OpenTie,
                    Some('W'),
                    l.osm_id,
                    0,
                    8,
                );
            }
        }
    }

    fn classify_shared_node_edge(
        &self,
        inc: &[(i64, usize, bool)],
        distinct_cids: &[i64],
    ) -> (CircuitLinkKind, u32) {
        let mut inc_lines: Vec<usize> = inc.iter().map(|&(_, li, _)| li).collect();
        inc_lines.sort_unstable();
        inc_lines.dedup();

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

        if !touches_bus && voltage_mismatch {
            (CircuitLinkKind::VoltageMismatch, 1)
        } else if all_high_conf {
            (CircuitLinkKind::SharedNode, 20)
        } else {
            (CircuitLinkKind::SharedNode, 5)
        }
    }
}
