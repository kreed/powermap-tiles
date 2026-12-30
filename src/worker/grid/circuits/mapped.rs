use std::collections::{HashMap, HashSet};

use super::super::seeds::{CORE_MIN_VOLTAGE, Dsu, LineFreq};
use super::{
    BarrierKind, LineInput, MappedCircuitInput, NonBridgingReason, SolvedCircuit,
    SolvedCircuitKind, SolvedCircuitMember, Stage1Ctx, format_voltage_pretty,
    format_voltages_pretty, merge_bbox, merge_freq, push_line_voltages,
};

fn count_dsu_components(n: usize, dsu: &mut Dsu, active: &[usize]) -> usize {
    let mut roots = HashSet::with_capacity(n);
    for &i in active {
        roots.insert(dsu.find(i));
    }
    roots.len()
}

/// Check whether a mapped AC circuit has an interior electrical barrier that cuts
/// across the circuit (making the whole mapped circuit `non_bridging`), vs. only
/// endpoint barriers at outer terminals of a connected circuit.
///
/// Two key edge cases handled cleanly:
/// 1. Terminal prefixes/suffixes of `OpaqueConverterYard` vertices (where a mapped
///    AC line enters and terminates inside an opaque converter polygon) do not mark
///    the circuit open; only passing *through* an opaque converter yard with
///    unblocked vertices on both sides does.
/// 2. A pre-existing OSM topology gap elsewhere in a multi-way relation combined
///    with an endpoint switch does not falsely blame the endpoint switch: we only
///    flag a multi-way barrier if unioning *with* blocked nodes strictly reduces
///    the number of connected components compared to unioning without them.
pub(super) fn detect_mapped_circuit_interior_barrier(
    member_line_indices: &[usize],
    lines: &[LineInput],
    blocked_nodes: &HashMap<i64, BarrierKind>,
) -> Option<(BarrierKind, i64)> {
    if member_line_indices.is_empty() || blocked_nodes.is_empty() {
        return None;
    }

    let is_opaque = |nid: &i64| {
        matches!(
            blocked_nodes.get(nid),
            Some(BarrierKind::OpaqueConverterYard)
        )
    };

    let mut explicit_way_count: HashMap<i64, (usize, BarrierKind)> = HashMap::new();
    let mut any_blocked: Option<(BarrierKind, i64)> = None;

    for &line_idx in member_line_indices {
        let nodes = &lines[line_idx].nodes;
        let len = nodes.len();

        // Find the first and last non-`OpaqueConverterYard` vertex along this way so
        // terminal opaque-converter prefixes/suffixes are not treated as interior cuts.
        let first_non_opaque = nodes.iter().position(|n| !is_opaque(n));
        let last_non_opaque = nodes.iter().rposition(|n| !is_opaque(n));

        let mut seen_explicit: HashSet<i64> = HashSet::new();
        for (pos, &nid) in nodes.iter().enumerate() {
            let Some(&bkind) = blocked_nodes.get(&nid) else {
                continue;
            };
            if any_blocked.is_none() {
                any_blocked = Some((bkind, nid));
            }
            if matches!(bkind, BarrierKind::OpaqueConverterYard) {
                if let (Some(lo), Some(hi)) = (first_non_opaque, last_non_opaque)
                    && pos > lo
                    && pos < hi
                {
                    return Some((bkind, nid));
                }
                continue;
            }
            // Explicit barrier (`Switch`, `JumperNo`, `Converter`):
            if pos > 0 && pos + 1 < len {
                return Some((bkind, nid));
            }
            if seen_explicit.insert(nid) {
                let entry = explicit_way_count.entry(nid).or_insert((0, bkind));
                entry.0 += 1;
                if entry.0 >= 2 {
                    return Some((entry.1, nid));
                }
            }
        }
    }

    if member_line_indices.len() >= 2
        && let Some((fallback_bkind, fallback_nid)) = any_blocked
    {
        // Only check connectivity across ways that have at least one unblocked vertex
        // (so a terminal stub completely inside an opaque converter yard doesn't
        // look like a disconnected second AC segment).
        let unblocked_ways: Vec<usize> = member_line_indices
            .iter()
            .enumerate()
            .filter(|&(_, &line_idx)| {
                lines[line_idx]
                    .nodes
                    .iter()
                    .any(|nid| !blocked_nodes.contains_key(nid))
            })
            .map(|(local_i, _)| local_i)
            .collect();
        if unblocked_ways.len() >= 2 {
            let n = member_line_indices.len();
            let mut dsu_without = Dsu::new(n);
            let mut dsu_with = Dsu::new(n);
            let mut unblocked_owner: HashMap<i64, usize> = HashMap::new();
            let mut all_owner: HashMap<i64, usize> = HashMap::new();
            let mut bridging_barrier: Option<(BarrierKind, i64)> = None;

            for (local_i, &line_idx) in member_line_indices.iter().enumerate() {
                for &nid in &lines[line_idx].nodes {
                    if let Some(&prev) = all_owner.get(&nid) {
                        dsu_with.union(prev, local_i);
                    } else {
                        all_owner.insert(nid, local_i);
                    }
                    if let Some(&bkind) = blocked_nodes.get(&nid) {
                        if bridging_barrier.is_none()
                            && all_owner.get(&nid).is_some_and(|&prev| prev != local_i)
                        {
                            bridging_barrier = Some((bkind, nid));
                        }
                        continue;
                    }
                    if let Some(&prev) = unblocked_owner.get(&nid) {
                        dsu_without.union(prev, local_i);
                    } else {
                        unblocked_owner.insert(nid, local_i);
                    }
                }
            }

            let comps_without = count_dsu_components(n, &mut dsu_without, &unblocked_ways);
            let comps_with = count_dsu_components(n, &mut dsu_with, &unblocked_ways);
            if comps_with < comps_without {
                return Some(bridging_barrier.unwrap_or((fallback_bkind, fallback_nid)));
            }
        }
    }

    None
}

impl Stage1Ctx<'_> {
    /// Pass 1: Resolve explicit OSM `power=circuit` / `route=power` relations atomically.
    pub(super) fn resolve_mapped_circuits(&mut self, mapped_circuits: &[MappedCircuitInput]) {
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
            let mut member_max_voltage: Option<i32> = None;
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
                member_max_voltage = member_max_voltage.max(l.max_voltage);
                push_line_voltages(&mut member_voltages, l);
                merge_bbox(&mut bbox, l.bbox);
                lat_sum += l.lat;
                lon_sum += l.lon;
                coord_count += 1;
                anchor_osm_id = anchor_osm_id.min(l.osm_id);
                way_ids_present.push(l.osm_id);
            }
            let max_voltage = mc.max_voltage.or(member_max_voltage);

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

            self.push_circuit(
                SolvedCircuit {
                    circuit_id: mc.osm_id,
                    kind: SolvedCircuitKind::MappedCircuit,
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
                    anomalies: Vec::new(),
                },
                Vec::new(),
            );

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
}
