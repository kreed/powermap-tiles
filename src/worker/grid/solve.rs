use std::collections::{HashMap, HashSet};

use tracing::warn;

use super::circuits::{CircuitSolveOutput, LineInput, SolvedCircuitKind, SolvedCircuitMember};
use super::seams::{
    SeamAnchor, SeamCut, SeamElement, circuit_min_dist_to_point, find_weighted_circuit_seams,
};
use super::seeds::{Dsu, GridSeed, MAX_PERSISTED_SEAM_CORRIDORS, MIN_UNNAMED_KM, haversine_km};

#[derive(Debug, Clone)]
pub struct GridStatRow {
    pub grid_id: String,
    pub name: Option<String>,
    pub way_count: i32,
    pub approx_km: f64,
    pub max_voltage: Option<i32>,
    pub colliding_seeds: Option<Vec<String>>,
    pub seams_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridMembership {
    pub osm_type: char,
    pub osm_id: i64,
    pub grid_id: String,
    pub grid_ids: Option<Vec<String>>,
}

/// One contiguous vertex slice `[v_start..=v_end]` (1-based inclusive, matching
/// PostGIS `ST_PointN`) of an unsplit unmapped OSM way partitioned across one
/// or more interior electrical barriers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSplitPart {
    pub osm_id: i64,
    pub part_idx: i64,
    pub v_start: i32,
    pub v_end: i32,
    pub expected_npoints: i32,
    pub grid_id: Option<String>,
    pub grid_ids: Option<Vec<String>>,
    pub circuit_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct PersistedSeamRow {
    pub seed_a: String,
    pub seed_b: String,
    pub corridor_idx: i32,
    pub hop_idx: i32,
    pub element_kind: String,
    pub circuit_id: Option<i64>,
    pub osm_type: Option<char>,
    pub osm_id: Option<i64>,
    pub reason: String,
    pub label: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub bbox: [f64; 4],
}

#[derive(Debug, Clone)]
pub struct Stage2Output {
    pub circuit_grid_ids: HashMap<i64, String>,
    pub memberships: Vec<GridMembership>,
    pub line_splits: Vec<LineSplitPart>,
    pub split_members: Vec<SolvedCircuitMember>,
    pub stats: Vec<GridStatRow>,
    pub seams: Vec<PersistedSeamRow>,
    pub seed_collisions: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct GridRunSummary {
    pub grids: usize,
    pub members: usize,
    pub circuits: usize,
    pub collisions: usize,
    pub elapsed_ms: u64,
}

pub(crate) struct CompAcc {
    pub way_count: usize,
    pub approx_km: f64,
    pub max_voltage: Option<i32>,
    pub anchor_is_split: bool,
    pub anchor_voltage: i32,
    pub anchor_osm_id: i64,
}

pub(crate) struct Stage2Topology<'a> {
    pub dsu: Dsu,
    pub comps: HashMap<usize, CompAcc>,
    pub root_seeds: HashMap<usize, Vec<(&'a GridSeed, usize)>>,
}

/// Build the pure-circuit-graph Stage 2 connected components and seed anchors.
///
/// Works identically for full solves (where `lines` is populated) and fast
/// non-spatial Stage 2 solves (where `lines` is empty and components are
/// aggregated directly from persisted `SolvedCircuit` metadata + bboxes).
pub(crate) fn build_stage2_topology<'a>(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    seeds: &'a [GridSeed],
) -> Stage2Topology<'a> {
    let nc = circuit_out.circuits.len();
    let mut cid_to_idx: HashMap<i64, usize> = HashMap::with_capacity(nc);
    for (idx, c) in circuit_out.circuits.iter().enumerate() {
        cid_to_idx.insert(c.circuit_id, idx);
    }

    let mut dsu = Dsu::new(nc);
    for e in &circuit_out.edges {
        let (Some(&ia), Some(&ib)) = (cid_to_idx.get(&e.circuit_a), cid_to_idx.get(&e.circuit_b))
        else {
            continue;
        };
        let ca = &circuit_out.circuits[ia];
        let cb = &circuit_out.circuits[ib];
        if !ca.is_active_ac() || !cb.is_active_ac() || ca.freq.conflicts_with(cb.freq) {
            continue;
        }
        dsu.union(ia, ib);
    }

    let comps = if !lines.is_empty() {
        accumulate_components_from_lines(circuit_out, lines, &cid_to_idx, &mut dsu)
    } else {
        accumulate_components_from_circuits(circuit_out, &mut dsu)
    };

    // Match curated seeds to the largest compatible component within `seed.radius_km`.
    let mut way_to_idx: HashMap<i64, usize> = HashMap::with_capacity(lines.len());
    for (idx, l) in lines.iter().enumerate() {
        way_to_idx.insert(l.osm_id, idx);
    }

    let mut root_seeds: HashMap<usize, Vec<(&'a GridSeed, usize)>> = HashMap::new();
    for seed in seeds {
        let mut best: Option<(usize, f64, i32, f64)> = None;
        for (cidx, c) in circuit_out.circuits.iter().enumerate() {
            if !c.is_active_ac() || c.freq.conflicts_with(seed.freq) {
                continue;
            }
            let dist = if !lines.is_empty() {
                circuit_min_dist_to_point(c, lines, &way_to_idx, seed.lat, seed.lon)
            } else {
                if c.bbox == [0.0, 0.0, 0.0, 0.0] {
                    continue;
                }
                let clamped_lon = seed.lon.clamp(c.bbox[0], c.bbox[2]);
                let clamped_lat = seed.lat.clamp(c.bbox[1], c.bbox[3]);
                haversine_km(seed.lat, seed.lon, clamped_lat, clamped_lon)
            };
            if dist > seed.radius_km {
                continue;
            }
            let root = dsu.find(cidx);
            let comp_km = comps.get(&root).map_or(0.0, |acc| acc.approx_km);
            let v = c.max_voltage.unwrap_or(0);
            let better = match best {
                None => true,
                Some((_, best_km, best_v, best_d)) => {
                    comp_km > best_km
                        || (comp_km == best_km && (v > best_v || (v == best_v && dist < best_d)))
                }
            };
            if better {
                best = Some((cidx, comp_km, v, dist));
            }
        }
        if let Some((cidx, _, _, _)) = best {
            let root = dsu.find(cidx);
            root_seeds.entry(root).or_default().push((seed, cidx));
        }
    }

    Stage2Topology {
        dsu,
        comps,
        root_seeds,
    }
}

fn accumulate_components_from_lines(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    cid_to_idx: &HashMap<i64, usize>,
    dsu: &mut Dsu,
) -> HashMap<usize, CompAcc> {
    let mut comps: HashMap<usize, CompAcc> = HashMap::new();
    let mut counted_roots: Vec<usize> = Vec::new();
    let mut line_active_cidxs: Vec<usize> = Vec::new();

    for (li, l) in lines.iter().enumerate() {
        line_active_cidxs.clear();
        let (rs, re) = circuit_out.line_run_range[li];
        let is_split = if re > rs {
            for ridx in rs..re {
                if let Some(cid) = circuit_out.run_circuits[ridx]
                    && let Some(&cidx) = cid_to_idx.get(&cid)
                    && circuit_out.circuits[cidx].is_active_ac()
                {
                    line_active_cidxs.push(cidx);
                }
            }
            re - rs > 1
        } else {
            for &cid in &circuit_out.line_circuits[li] {
                if let Some(&cidx) = cid_to_idx.get(&cid)
                    && circuit_out.circuits[cidx].is_active_ac()
                {
                    line_active_cidxs.push(cidx);
                }
            }
            line_active_cidxs.len() > 1
        };

        if line_active_cidxs.is_empty() {
            continue;
        }

        let km_per_slot = l.length_km / line_active_cidxs.len() as f64;
        counted_roots.clear();
        for &cidx in &line_active_cidxs {
            let root = dsu.find(cidx);
            let seg_v = circuit_out.circuits[cidx].max_voltage.or(l.max_voltage);
            let v = seg_v.unwrap_or(0);
            let acc = comps.entry(root).or_insert(CompAcc {
                way_count: 0,
                approx_km: 0.0,
                max_voltage: seg_v,
                anchor_is_split: is_split,
                anchor_voltage: v,
                anchor_osm_id: l.osm_id,
            });
            if !counted_roots.contains(&root) {
                counted_roots.push(root);
                acc.way_count += 1;
            }
            acc.approx_km += km_per_slot;
            acc.max_voltage = match (acc.max_voltage, seg_v) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let better_anchor = (!is_split && acc.anchor_is_split)
                || (is_split == acc.anchor_is_split
                    && (v > acc.anchor_voltage
                        || (v == acc.anchor_voltage && l.osm_id < acc.anchor_osm_id)));
            if better_anchor {
                acc.anchor_is_split = is_split;
                acc.anchor_voltage = v;
                acc.anchor_osm_id = l.osm_id;
            }
        }
    }
    comps
}

fn accumulate_components_from_circuits(
    circuit_out: &CircuitSolveOutput,
    dsu: &mut Dsu,
) -> HashMap<usize, CompAcc> {
    // Count how many active AC circuits share each way so shared-pylon double-circuit
    // corridors don't double-count route length in fast non-spatial Stage 2.
    let mut way_active_count: HashMap<i64, usize> = HashMap::new();
    for c in &circuit_out.circuits {
        if !c.is_active_ac() {
            continue;
        }
        for &wid in &c.way_ids {
            *way_active_count.entry(wid).or_insert(0) += 1;
        }
    }

    let mut comps: HashMap<usize, CompAcc> = HashMap::new();
    let mut comp_ways_seen: HashMap<usize, HashSet<i64>> = HashMap::new();
    for (cidx, c) in circuit_out.circuits.iter().enumerate() {
        if !c.is_active_ac() {
            continue;
        }
        let root = dsu.find(cidx);
        let has_ways = !c.way_ids.is_empty();
        let v = c.max_voltage.unwrap_or(0);
        let acc = comps.entry(root).or_insert(CompAcc {
            way_count: 0,
            approx_km: 0.0,
            max_voltage: c.max_voltage,
            anchor_is_split: false,
            anchor_voltage: -1,
            anchor_osm_id: i64::MAX,
        });
        let eff_km = if has_ways {
            let share_sum: f64 = c
                .way_ids
                .iter()
                .map(|wid| 1.0 / (*way_active_count.get(wid).unwrap_or(&1)).max(1) as f64)
                .sum();
            c.length_km * (share_sum / c.way_ids.len() as f64)
        } else {
            c.length_km
        };
        acc.approx_km += eff_km;
        acc.max_voltage = match (acc.max_voltage, c.max_voltage) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let seen = comp_ways_seen.entry(root).or_default();
        for &wid in &c.way_ids {
            if seen.insert(wid) {
                acc.way_count += 1;
            }
        }
        // Match full Stage 2 (`accumulate_components_from_lines`): only circuits owning
        // line ways anchor unnamed `#<way_osm_id>` grid IDs (never wayless coarse buses).
        if has_ways
            && (v > acc.anchor_voltage
                || (v == acc.anchor_voltage && c.anchor_osm_id < acc.anchor_osm_id))
        {
            acc.anchor_voltage = v;
            acc.anchor_osm_id = c.anchor_osm_id;
        }
    }
    for acc in comps.values_mut() {
        if acc.anchor_osm_id == i64::MAX {
            acc.anchor_osm_id = 0;
        }
    }
    comps
}

fn split_grid_fields(grids: Vec<String>) -> (Option<String>, Option<Vec<String>>) {
    match grids.len() {
        0 => (None, None),
        1 => (grids.into_iter().next(), None),
        _ => {
            let primary = grids[0].clone();
            (Some(primary), Some(grids))
        }
    }
}

fn resolve_circuit_grid_set(
    cids: impl IntoIterator<Item = i64>,
    circuit_grid_ids: &HashMap<i64, String>,
) -> Vec<String> {
    let mut grids: Vec<String> = Vec::new();
    for cid in cids {
        if let Some(gid) = circuit_grid_ids.get(&cid)
            && !grids.contains(gid)
        {
            grids.push(gid.clone());
        }
    }
    grids.sort();
    grids
}

/// Partition an unsplit unmapped OSM way's vertex range `0..node_count` into
/// gap-free, contiguous 1-based inclusive `[v_start..=v_end]` slices matching
/// its unblocked runs, resolved grids, and owning synthetic circuits.
pub(crate) fn partition_split_way(
    osm_id: i64,
    node_count: usize,
    runs: &[(usize, usize)],
    run_grids: &[Vec<String>],
    run_circuits: &[Option<i64>],
) -> Vec<LineSplitPart> {
    debug_assert_eq!(runs.len(), run_grids.len());
    debug_assert_eq!(runs.len(), run_circuits.len());
    if node_count < 2 || runs.is_empty() {
        return Vec::new();
    }
    let Ok(expected_npoints) = i32::try_from(node_count) else {
        return Vec::new();
    };

    let last_idx = node_count - 1;
    let mut raw: Vec<(usize, usize, Vec<String>, Option<i64>)> = Vec::with_capacity(runs.len() + 2);
    let mut cursor = 0usize;

    for ((&(s, e), grids), &cid) in runs.iter().zip(run_grids.iter()).zip(run_circuits.iter()) {
        let left = s.saturating_sub(1);
        let right = e.min(last_idx);
        if left > cursor {
            raw.push((cursor, left, Vec::new(), None));
        }
        if left < right {
            raw.push((left, right, grids.clone(), cid));
            cursor = right;
        }
    }
    if cursor < last_idx {
        raw.push((cursor, last_idx, Vec::new(), None));
    }

    let mut merged: Vec<(usize, usize, Vec<String>, Option<i64>)> = Vec::with_capacity(raw.len());
    for (a, b, grids, cid) in raw {
        if let Some(prev) = merged.last_mut()
            && prev.1 == a
            && prev.2 == grids
            && prev.3 == cid
        {
            prev.1 = b;
            continue;
        }
        merged.push((a, b, grids, cid));
    }

    merged
        .into_iter()
        .enumerate()
        .map(|(part_idx, (a, b, grids, cid))| {
            let (grid_id, grid_ids) = split_grid_fields(grids);
            LineSplitPart {
                osm_id,
                part_idx: part_idx as i64,
                v_start: (a + 1) as i32,
                v_end: (b + 1) as i32,
                expected_npoints,
                grid_id,
                grid_ids,
                circuit_id: cid,
            }
        })
        .collect()
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn format_seams_summary_json(seams: &[PersistedSeamRow]) -> Option<String> {
    if seams.is_empty() {
        return None;
    }
    let mut out = String::from("[");
    let mut seen_corridors: HashSet<(&str, &str, i32)> = HashSet::new();
    let mut count = 0usize;
    for row in seams {
        if !seen_corridors.insert((row.seed_a.as_str(), row.seed_b.as_str(), row.corridor_idx)) {
            continue;
        }
        if count > 0 {
            out.push(',');
        }
        use std::fmt::Write as _;
        let _ = write!(
            out,
            "{{\"a\":{},\"b\":{},\"k\":{},\"r\":{},\"lat\":{:.5},\"lon\":{:.5},\"bbox\":[{:.5},{:.5},{:.5},{:.5}]",
            json_escape(&row.seed_a),
            json_escape(&row.seed_b),
            json_escape(&row.element_kind),
            json_escape(&row.reason),
            row.lat,
            row.lon,
            row.bbox[0],
            row.bbox[1],
            row.bbox[2],
            row.bbox[3],
        );
        if let Some(cid) = row.circuit_id {
            let _ = write!(out, ",\"cid\":{cid}");
        }
        if let (Some(t), Some(id)) = (row.osm_type, row.osm_id) {
            let _ = write!(out, ",\"ot\":\"{t}\",\"oid\":{id}");
        }
        if let Some(ref lbl) = row.label {
            let _ = write!(out, ",\"l\":{}", json_escape(lbl));
        }
        out.push('}');
        count += 1;
        if count >= 20 {
            break;
        }
    }
    out.push(']');
    Some(out)
}

fn seam_element_label(elem: &SeamElement, circuit_out: &CircuitSolveOutput) -> Option<String> {
    match elem {
        SeamElement::Circuit {
            circuit_id,
            kind,
            substation,
            ..
        } => {
            if let Some(c) = circuit_out
                .circuits
                .iter()
                .find(|c| c.circuit_id == *circuit_id)
                && let Some(first_sub) = c.substation_names.first()
            {
                return Some(first_sub.clone());
            }
            match (kind, substation) {
                (
                    SolvedCircuitKind::SyntheticBusCoarse | SolvedCircuitKind::SyntheticBusFine,
                    Some((t, id)),
                ) => Some(format!("Substation {t}{id}")),
                (SolvedCircuitKind::MappedCircuit, _) => Some(format!("Circuit #{circuit_id}")),
                _ => None,
            }
        }
        SeamElement::Node { osm_id, .. } => Some(format!("node/{osm_id}")),
    }
}

/// Pure-Rust Stage 2 synchronous grid solver operating strictly on the Stage 1
/// circuit graph (`CircuitSolveOutput`).
pub fn solve_grids_from_circuits(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    seeds: &[GridSeed],
) -> Stage2Output {
    let mut topo = build_stage2_topology(circuit_out, lines, seeds);

    // 1. Detect colliding seeds & compute weighted min-cut seam corridors automatically.
    let mut seed_collisions = 0usize;
    let mut persisted_seams: Vec<PersistedSeamRow> = Vec::new();
    let mut root_seams_map: HashMap<usize, Vec<PersistedSeamRow>> = HashMap::new();

    let mut colliding_roots: Vec<usize> = topo
        .root_seeds
        .iter()
        .filter(|(_, list)| list.len() > 1)
        .map(|(&root, _)| root)
        .collect();
    colliding_roots.sort_unstable();

    for root in colliding_roots {
        let list = topo.root_seeds[&root].clone();
        let primary = list[0].0;
        let mut pairs: Vec<(&GridSeed, &GridSeed, f64)> = Vec::new();
        for i in 0..list.len() {
            for j in (i + 1)..list.len() {
                let a = list[i].0;
                let b = list[j].0;
                let dist = haversine_km(a.lat, a.lon, b.lat, b.lon);
                pairs.push((a, b, dist));
            }
        }
        pairs.sort_by(|x, y| x.2.total_cmp(&y.2));
        seed_collisions += list.len().saturating_sub(1);

        for (seed_a, seed_b, _) in pairs {
            let cut = find_weighted_circuit_seams(
                circuit_out,
                lines,
                &mut topo,
                root,
                &SeamAnchor::from_seed(seed_a),
                &SeamAnchor::from_seed(seed_b),
                MAX_PERSISTED_SEAM_CORRIDORS,
            );
            match cut {
                SeamCut::MinCut(corridors) => {
                    warn!(
                        seed_a = seed_a.grid_id,
                        seed_b = seed_b.grid_id,
                        corridors = corridors.len(),
                        "synchronous grid seed collision detected (weighted seams computed)"
                    );
                    let (sa, sb) = if seed_a.grid_id <= seed_b.grid_id {
                        (seed_a.grid_id, seed_b.grid_id)
                    } else {
                        (seed_b.grid_id, seed_a.grid_id)
                    };
                    for (corridor_idx, corridor) in corridors.iter().enumerate() {
                        for (hop_idx, elem) in corridor.hops.iter().enumerate() {
                            let (osm_type, osm_id) = elem.osm_ref();
                            let (lat, lon) = elem.coords();
                            let row = PersistedSeamRow {
                                seed_a: sa.to_owned(),
                                seed_b: sb.to_owned(),
                                corridor_idx: corridor_idx as i32,
                                hop_idx: hop_idx as i32,
                                element_kind: elem.element_kind().to_owned(),
                                circuit_id: elem.circuit_id(),
                                osm_type,
                                osm_id,
                                reason: elem.reason().to_owned(),
                                label: seam_element_label(elem, circuit_out),
                                lat,
                                lon,
                                bbox: elem.bbox(),
                            };
                            root_seams_map.entry(root).or_default().push(row.clone());
                            persisted_seams.push(row);
                        }
                    }
                }
                other => {
                    warn!(
                        seed_a = primary.grid_id,
                        seed_b = seed_b.grid_id,
                        cut = ?other,
                        "synchronous grid seed collision detected"
                    );
                }
            }
        }
    }

    // 2. Assign final (grid_id, display_name) to qualifying components in deterministic order.
    let mut ordered_comps: Vec<(usize, CompAcc)> = topo.comps.into_iter().collect();
    ordered_comps.sort_by(|(root_a, a), (root_b, b)| {
        b.approx_km
            .partial_cmp(&a.approx_km)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.anchor_osm_id.cmp(&b.anchor_osm_id))
            .then_with(|| root_a.cmp(root_b))
    });

    let mut used_ids: HashSet<String> = HashSet::with_capacity(ordered_comps.len());
    let mut root_label: HashMap<usize, (String, Option<String>)> = HashMap::new();
    let mut stats: Vec<GridStatRow> = Vec::new();

    for (root, acc) in ordered_comps {
        let (grid_id, name, colliding_seeds) = if let Some(seeds_here) = topo.root_seeds.get(&root)
        {
            let s = seeds_here[0].0;
            let colliding = if seeds_here.len() > 1 {
                let mut ids: Vec<String> = seeds_here
                    .iter()
                    .map(|(seed, _)| seed.grid_id.to_owned())
                    .collect();
                ids.sort();
                Some(ids)
            } else {
                None
            };
            (s.grid_id.to_owned(), Some(s.name.to_owned()), colliding)
        } else if acc.approx_km >= MIN_UNNAMED_KM {
            let base = format!("#{}", acc.anchor_osm_id);
            let id = if used_ids.contains(&base) {
                let mut suffix = 2usize;
                loop {
                    let cand = format!("{base}-{suffix}");
                    if !used_ids.contains(&cand) {
                        break cand;
                    }
                    suffix += 1;
                }
            } else {
                base
            };
            (id, None, None)
        } else {
            continue;
        };
        used_ids.insert(grid_id.clone());

        let seams_json = root_seams_map
            .get(&root)
            .and_then(|rows| format_seams_summary_json(rows));

        stats.push(GridStatRow {
            grid_id: grid_id.clone(),
            name: name.clone(),
            way_count: i32::try_from(acc.way_count).unwrap_or(i32::MAX),
            approx_km: (acc.approx_km * 10.0).round() / 10.0,
            max_voltage: acc.max_voltage,
            colliding_seeds,
            seams_json,
        });
        root_label.insert(root, (grid_id, name));
    }

    stats.sort_by(|a, b| {
        b.approx_km
            .partial_cmp(&a.approx_km)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.grid_id.cmp(&b.grid_id))
    });

    // 3. Assign scalar `grid_id` directly onto each active AC solved circuit.
    let mut circuit_grid_ids: HashMap<i64, String> =
        HashMap::with_capacity(circuit_out.circuits.len());
    for (cidx, c) in circuit_out.circuits.iter().enumerate() {
        if !c.is_active_ac() {
            continue;
        }
        let root = topo.dsu.find(cidx);
        if let Some((gid, _)) = root_label.get(&root) {
            circuit_grid_ids.insert(c.circuit_id, gid.clone());
        }
    }

    // 4. Project child feature memberships & split-way parts from solved circuits.
    let (memberships, line_splits, split_members) =
        project_child_memberships(circuit_out, lines, &circuit_grid_ids);

    Stage2Output {
        circuit_grid_ids,
        memberships,
        line_splits,
        split_members,
        stats,
        seams: persisted_seams,
        seed_collisions,
    }
}

fn project_child_memberships(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    circuit_grid_ids: &HashMap<i64, String>,
) -> (
    Vec<GridMembership>,
    Vec<LineSplitPart>,
    Vec<SolvedCircuitMember>,
) {
    let mut memberships: Vec<GridMembership> =
        Vec::with_capacity(lines.len() + circuit_out.substation_incident_circuits.len());
    let mut line_splits: Vec<LineSplitPart> = Vec::new();
    let mut split_members: Vec<SolvedCircuitMember> = Vec::new();
    let mut way_ids_set: HashSet<i64> = HashSet::with_capacity(lines.len());

    for (li, l) in lines.iter().enumerate() {
        way_ids_set.insert(l.osm_id);
        let (rs, re) = circuit_out.line_run_range[li];
        let num_runs = re - rs;
        if num_runs <= 1 {
            let grids = if num_runs == 1 {
                resolve_circuit_grid_set(circuit_out.run_circuits[rs], circuit_grid_ids)
            } else {
                resolve_circuit_grid_set(
                    circuit_out.line_circuits[li].iter().copied(),
                    circuit_grid_ids,
                )
            };
            if let (Some(grid_id), grid_ids) = split_grid_fields(grids) {
                memberships.push(GridMembership {
                    osm_type: 'W',
                    osm_id: l.osm_id,
                    grid_id,
                    grid_ids,
                });
            }
            continue;
        }

        let run_cids: Vec<Option<i64>> = circuit_out.run_circuits[rs..re].to_vec();
        let run_grids: Vec<Vec<String>> = run_cids
            .iter()
            .map(|&cid| resolve_circuit_grid_set(cid, circuit_grid_ids))
            .collect();

        if run_grids.iter().all(|g| g == &run_grids[0])
            && run_cids.iter().all(|c| c == &run_cids[0])
        {
            if let (Some(grid_id), grid_ids) = split_grid_fields(run_grids[0].clone()) {
                memberships.push(GridMembership {
                    osm_type: 'W',
                    osm_id: l.osm_id,
                    grid_id,
                    grid_ids,
                });
            }
            continue;
        }

        let parts = partition_split_way(
            l.osm_id,
            l.nodes.len(),
            &circuit_out.line_runs[rs..re],
            &run_grids,
            &run_cids,
        );
        for p in &parts {
            if let Some(cid) = p.circuit_id {
                split_members.push(SolvedCircuitMember {
                    circuit_id: cid,
                    member_kind: 'L',
                    osm_type: 'W',
                    osm_id: p.osm_id,
                    part_idx: p.part_idx,
                });
            }
        }
        line_splits.extend(parts);
    }

    let mut sub_keys: Vec<(char, i64)> = circuit_out
        .substation_incident_circuits
        .keys()
        .copied()
        .collect();
    sub_keys.sort_unstable();
    for (stype, sid) in sub_keys {
        if stype == 'W' && way_ids_set.contains(&sid) {
            continue;
        }
        let cids = &circuit_out.substation_incident_circuits[&(stype, sid)];
        let grids = resolve_circuit_grid_set(cids.iter().copied(), circuit_grid_ids);
        if let (Some(grid_id), grid_ids) = split_grid_fields(grids) {
            memberships.push(GridMembership {
                osm_type: stype,
                osm_id: sid,
                grid_id,
                grid_ids,
            });
        }
    }

    (memberships, line_splits, split_members)
}

#[derive(Debug, Clone)]
pub struct HvdcLine {
    pub osm_id: i64,
    pub nodes: Vec<i64>,
    pub start_grids: Vec<String>,
    pub end_grids: Vec<String>,
    pub start_transition: Option<(char, i64)>,
    pub end_transition: Option<(char, i64)>,
}

/// Assigns a synchronous AC `grid_id` to active HVDC transmission corridors when
/// every terminal endpoint of the DC component shares the exact same unique AC
/// grid (i.e. exact set intersection across all terminals has cardinality 1).
pub fn resolve_intra_grid_hvdc(
    hvdc_lines: &[HvdcLine],
    blocked_nodes: &HashSet<i64>,
    crossing_nodes: &HashSet<i64>,
) -> Vec<(i64, String)> {
    if hvdc_lines.is_empty() {
        return Vec::new();
    }

    let mut dsu = Dsu::new(hvdc_lines.len());
    let mut normal_incidence: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut crossing_endpoints: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut transition_hits: HashMap<(char, i64), Vec<(usize, bool)>> = HashMap::new();

    for (idx, line) in hvdc_lines.iter().enumerate() {
        let mut seen_nodes: HashSet<i64> = HashSet::with_capacity(line.nodes.len());
        let first = line.nodes.first().copied();
        let last = line.nodes.last().copied();

        for &nid in &line.nodes {
            if !seen_nodes.insert(nid) || blocked_nodes.contains(&nid) {
                continue;
            }
            if crossing_nodes.contains(&nid) {
                if first == Some(nid) || last == Some(nid) {
                    crossing_endpoints.entry(nid).or_default().push(idx);
                }
                continue;
            }
            normal_incidence.entry(nid).or_default().push(idx);
        }

        if let Some(tr) = line.start_transition {
            transition_hits.entry(tr).or_default().push((idx, true));
        }
        if let Some(tr) = line.end_transition {
            transition_hits.entry(tr).or_default().push((idx, false));
        }
    }

    let mut node_degree: HashMap<i64, usize> = HashMap::new();
    for (nid, ways) in normal_incidence {
        let deg = ways.len();
        node_degree.insert(nid, deg);
        if deg >= 2 {
            let first = ways[0];
            for &other in &ways[1..] {
                dsu.union(first, other);
            }
        }
    }
    for (nid, ways) in crossing_endpoints {
        if ways.len() == 2 {
            dsu.union(ways[0], ways[1]);
            node_degree.insert(nid, 2);
        }
    }

    let mut bridged_endpoints: HashSet<(usize, bool)> = HashSet::new();
    for hits in transition_hits.values() {
        if hits.len() >= 2 {
            let first = hits[0].0;
            for &(idx, is_start) in hits {
                dsu.union(first, idx);
                bridged_endpoints.insert((idx, is_start));
            }
        }
    }

    let mut components: HashMap<usize, Vec<usize>> = HashMap::new();
    for idx in 0..hvdc_lines.len() {
        components.entry(dsu.find(idx)).or_default().push(idx);
    }

    let mut assignments: Vec<(i64, String)> = Vec::new();
    for ways in components.into_values() {
        let mut terminals: Vec<&[String]> = Vec::new();
        for &idx in &ways {
            let line = &hvdc_lines[idx];
            let first = line.nodes.first().copied();
            let last = line.nodes.last().copied();
            let is_unblocked_closed_ring = line.nodes.len() >= 2
                && first.is_some()
                && first == last
                && !blocked_nodes.contains(&first.unwrap());
            if is_unblocked_closed_ring {
                continue;
            }

            let check_end = |is_start: bool, nid: Option<i64>| -> bool {
                if bridged_endpoints.contains(&(idx, is_start)) {
                    return false;
                }
                if let Some(n) = nid
                    && !blocked_nodes.contains(&n)
                    && node_degree.get(&n).copied().unwrap_or(0) >= 2
                {
                    return false;
                }
                true
            };

            if check_end(true, first) {
                terminals.push(line.start_grids.as_slice());
            }
            if check_end(false, last) {
                terminals.push(line.end_grids.as_slice());
            }
        }

        if terminals.len() < 2 {
            continue;
        }
        let mut common: HashSet<&str> = terminals[0].iter().map(String::as_str).collect();
        for term in &terminals[1..] {
            if common.is_empty() {
                break;
            }
            let term_set: HashSet<&str> = term.iter().map(String::as_str).collect();
            common.retain(|g| term_set.contains(g));
        }
        if common.len() == 1 {
            let grid_id = (*common.iter().next().unwrap()).to_owned();
            for &idx in &ways {
                assignments.push((hvdc_lines[idx].osm_id, grid_id.clone()));
            }
        }
    }

    assignments.sort_unstable_by_key(|(osm_id, _)| *osm_id);
    assignments
}

#[cfg(test)]
mod tests {
    use super::super::circuits::{
        BarrierKind, MappedCircuitInput, MappedRelationKind, OpenReason, SubstationInput,
        SubstationMode, format_voltage_pretty, solve_circuits,
    };
    use super::super::seeds::{GRID_SEEDS, LineFreq};
    use super::*;

    fn make_line(
        osm_id: i64,
        max_voltage: Option<i32>,
        freq: LineFreq,
        lat: f64,
        lon: f64,
        nodes: &[i64],
    ) -> LineInput {
        LineInput {
            osm_id,
            voltages: max_voltage.into_iter().collect(),
            max_voltage,
            voltage_pretty: max_voltage.map(format_voltage_pretty),
            freq,
            frequency_raw: match freq {
                LineFreq::Hz50 => Some("50".to_owned()),
                LineFreq::Hz60 => Some("60".to_owned()),
                _ => None,
            },
            is_dc: freq == LineFreq::Dc,
            line_subtype: None,
            operator: None,
            length_km: 20.0,
            lat,
            lon,
            bbox: [lon - 0.05, lat - 0.05, lon + 0.05, lat + 0.05],
            nodes: nodes.to_vec(),
            in_substation: None,
        }
    }

    fn make_sub(
        osm_type: char,
        osm_id: i64,
        mode: SubstationMode,
        way_ends: Vec<(i64, Option<bool>)>,
    ) -> SubstationInput {
        SubstationInput {
            osm_type,
            osm_id,
            name: Some(format!("Sub {osm_id}")),
            max_voltage: None,
            voltage_pretty: None,
            lat: 30.65,
            lon: -97.70,
            bbox: [-97.71, 30.64, -97.69, 30.66],
            mode,
            way_ends,
        }
    }

    fn make_mapped(
        osm_id: i64,
        rel_kind: MappedRelationKind,
        normally_open: bool,
        max_voltage: Option<i32>,
        freq: LineFreq,
        way_ids: &[i64],
    ) -> MappedCircuitInput {
        MappedCircuitInput {
            osm_id,
            rel_kind,
            normally_open,
            open_reason: normally_open.then_some(OpenReason::TaggedOpen),
            max_voltage,
            voltage_pretty: max_voltage.map(format_voltage_pretty),
            freq,
            frequency_raw: None,
            is_dc: freq == LineFreq::Dc,
            way_ids: way_ids.to_vec(),
            substation_refs: vec![],
            substation_names: vec![],
        }
    }

    fn run_two_stage(
        lines: &[LineInput],
        blocked: &HashMap<i64, BarrierKind>,
        crossing: &HashSet<i64>,
        subs: &[SubstationInput],
        mapped: &[MappedCircuitInput],
    ) -> (CircuitSolveOutput, Stage2Output) {
        let s1 = solve_circuits(lines, blocked, crossing, subs, mapped);
        let s2 = solve_grids_from_circuits(&s1, lines, GRID_SEEDS);
        (s1, s2)
    }

    #[test]
    fn isolates_grids_across_converters_detailed_yards_and_frequency_boundaries() {
        let lines = vec![
            make_line(1, Some(345_000), LineFreq::Hz60, 30.65, -97.70, &[10, 11]),
            make_line(2, Some(138_000), LineFreq::Hz60, 30.70, -97.60, &[12, 999]),
            make_line(3, Some(345_000), LineFreq::Hz60, 39.95, -82.99, &[999, 20]),
            make_line(4, Some(500_000), LineFreq::Hz50, 35.80, 139.85, &[30, 31]),
            make_line(5, Some(500_000), LineFreq::Hz60, 34.70, 135.50, &[40, 41]),
        ];
        let blocked = HashMap::from([(999, BarrierKind::Converter)]);
        let subs = vec![
            make_sub(
                'W',
                5001,
                SubstationMode::Coarse,
                vec![(1, None), (2, None)],
            ),
            make_sub(
                'W',
                5003,
                SubstationMode::Fine { has_barriers: true },
                vec![(2, None), (3, None)],
            ),
            make_sub(
                'W',
                5002,
                SubstationMode::Coarse,
                vec![(4, None), (5, None)],
            ),
        ];

        let (s1, s2) = run_two_stage(&lines, &blocked, &HashSet::new(), &subs, &[]);
        assert_eq!(s2.seed_collisions, 0);
        assert_eq!(s1.freq_blocked_subs, 1);

        let by_key: HashMap<_, _> = s2
            .memberships
            .iter()
            .map(|m| {
                (
                    (m.osm_type, m.osm_id),
                    (m.grid_id.as_str(), m.grid_ids.as_deref()),
                )
            })
            .collect();
        assert_eq!(by_key.get(&('W', 1)), Some(&("ERCOT", None)));
        assert_eq!(by_key.get(&('W', 2)), Some(&("ERCOT", None)));
        assert_eq!(by_key.get(&('W', 5001)), Some(&("ERCOT", None)));
        assert_eq!(by_key.get(&('W', 3)), Some(&("Eastern", None)));
        assert_eq!(by_key.get(&('W', 4)), Some(&("Japan-50Hz", None)));
        assert_eq!(by_key.get(&('W', 5)), Some(&("Japan-60Hz", None)));
        assert!(!by_key.contains_key(&('W', 5002)));
        assert_eq!(
            by_key.get(&('W', 5003)),
            Some(&(
                "ERCOT",
                Some(&["ERCOT".to_owned(), "Eastern".to_owned()][..])
            ))
        );
    }

    #[test]
    fn detects_seed_collision_persists_seams_and_assigns_deterministic_unnamed_ids() {
        let lines = vec![
            make_line(10, Some(345_000), LineFreq::Hz60, 30.65, -97.70, &[1, 500]),
            make_line(11, Some(345_000), LineFreq::Hz60, 39.95, -82.99, &[500, 2]),
            make_line(900, Some(110_000), LineFreq::Hz50, -17.7, 177.9, &[70, 71]),
            make_line(850, Some(132_000), LineFreq::Hz50, -17.8, 178.0, &[71, 72]),
            make_line(840, Some(132_000), LineFreq::Hz50, -17.8, 178.1, &[72, 73]),
        ];
        let (_s1, s2) = run_two_stage(&lines, &HashMap::new(), &HashSet::new(), &[], &[]);
        assert_eq!(s2.seed_collisions, 1);

        let colliding_stat = s2
            .stats
            .iter()
            .find(|st| st.colliding_seeds.is_some())
            .expect("expected colliding_seeds on merged grid stat");
        assert_eq!(
            colliding_stat.colliding_seeds.as_deref(),
            Some(&["ERCOT".to_owned(), "Eastern".to_owned()][..])
        );

        let by_key: HashMap<(char, i64), &str> = s2
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 900)), Some(&"#840"));
        assert_eq!(by_key.get(&('W', 850)), Some(&"#840"));
        assert_eq!(by_key.get(&('W', 840)), Some(&"#840"));
    }

    #[test]
    fn interior_blocked_node_splits_unmapped_way_and_carries_circuit_id_per_part() {
        let lines = vec![
            make_line(
                10,
                Some(138_000),
                LineFreq::Hz60,
                30.65,
                -97.70,
                &[100, 101],
            ),
            make_line(
                50,
                Some(138_000),
                LineFreq::Hz60,
                28.72,
                -100.49,
                &[101, 102, 900, 201],
            ),
            make_line(
                20,
                Some(138_000),
                LineFreq::Hz60,
                19.43,
                -99.13,
                &[201, 202],
            ),
            make_line(
                70,
                Some(345_000),
                LineFreq::Hz60,
                30.66,
                -97.69,
                &[100, 301, 902, 302, 100],
            ),
        ];
        let blocked = HashMap::from([(900, BarrierKind::Switch), (902, BarrierKind::Switch)]);

        let (_s1, s2) = run_two_stage(&lines, &blocked, &HashSet::new(), &[], &[]);
        assert_eq!(s2.seed_collisions, 0);
        assert_eq!(s2.line_splits.len(), 2);
        assert_eq!(s2.line_splits[0].osm_id, 50);
        assert_eq!(s2.line_splits[0].grid_id.as_deref(), Some("ERCOT"));
        assert!(s2.line_splits[0].circuit_id.is_some());
        assert_eq!(s2.line_splits[1].osm_id, 50);
        assert_eq!(s2.line_splits[1].grid_id.as_deref(), Some("CENACE-SIN"));
        assert!(s2.line_splits[1].circuit_id.is_some());
        assert_ne!(s2.line_splits[0].circuit_id, s2.line_splits[1].circuit_id);

        assert!(
            s2.memberships
                .iter()
                .any(|m| m.osm_type == 'W' && m.osm_id == 70 && m.grid_id == "ERCOT")
        );
    }

    #[test]
    fn multi_circuit_shared_pylon_isolates_grids_and_puts_grid_id_on_each_circuit() {
        let lines = vec![
            make_line(
                10,
                Some(345_000),
                LineFreq::Hz60,
                39.95,
                -82.99,
                &[100, 300],
            ),
            make_line(
                11,
                Some(345_000),
                LineFreq::Hz60,
                41.50,
                -104.00,
                &[302, 101],
            ),
            make_line(
                12,
                Some(345_000),
                LineFreq::Hz60,
                41.60,
                -103.80,
                &[101, 102],
            ),
            make_line(
                20,
                Some(230_000),
                LineFreq::Hz60,
                35.95,
                -114.95,
                &[200, 300],
            ),
            make_line(
                21,
                Some(230_000),
                LineFreq::Hz60,
                42.10,
                -104.80,
                &[302, 201],
            ),
            make_line(
                22,
                Some(230_000),
                LineFreq::Hz60,
                42.20,
                -105.00,
                &[201, 202],
            ),
            make_line(
                30,
                Some(345_000),
                LineFreq::Hz60,
                42.11,
                -104.88,
                &[300, 390, 301],
            ),
            make_line(
                31,
                Some(345_000),
                LineFreq::Hz60,
                42.12,
                -104.86,
                &[301, 391, 302],
            ),
            make_line(
                32,
                Some(69_000),
                LineFreq::Hz60,
                42.13,
                -104.87,
                &[390, 395],
            ),
        ];
        let mapped = vec![
            make_mapped(
                9001,
                MappedRelationKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[10, 30, 31, 11],
            ),
            make_mapped(
                9002,
                MappedRelationKind::Circuit,
                false,
                Some(230_000),
                LineFreq::Hz60,
                &[20, 30, 31, 21],
            ),
        ];

        let (s1, s2) = run_two_stage(&lines, &HashMap::new(), &HashSet::new(), &[], &mapped);
        assert_eq!(s2.seed_collisions, 0);
        assert_eq!(s1.multi_circuit_ways, 2);
        assert_eq!(
            s2.circuit_grid_ids.get(&9001).map(String::as_str),
            Some("Eastern")
        );
        assert_eq!(
            s2.circuit_grid_ids.get(&9002).map(String::as_str),
            Some("WECC")
        );

        let by_key: HashMap<_, _> = s2
            .memberships
            .iter()
            .map(|m| {
                (
                    (m.osm_type, m.osm_id),
                    (m.grid_id.as_str(), m.grid_ids.as_deref()),
                )
            })
            .collect();
        let dual = Some(&["Eastern".to_owned(), "WECC".to_owned()][..]);
        assert_eq!(by_key.get(&('W', 30)), Some(&("Eastern", dual)));
        assert_eq!(by_key.get(&('W', 31)), Some(&("Eastern", dual)));
        assert_eq!(by_key.get(&('W', 12)), Some(&("Eastern", None)));
        assert_eq!(by_key.get(&('W', 22)), Some(&("WECC", None)));
    }

    #[test]
    fn mapped_circuit_with_interior_barrier_is_treated_as_open_atomically() {
        let lines = vec![
            make_line(
                10,
                Some(345_000),
                LineFreq::Hz60,
                39.95,
                -82.99,
                &[100, 101],
            ),
            make_line(
                20,
                Some(230_000),
                LineFreq::Hz60,
                35.95,
                -114.95,
                &[200, 201],
            ),
            make_line(
                30,
                Some(230_000),
                LineFreq::Hz60,
                38.00,
                -100.00,
                &[101, 999, 201],
            ),
        ];
        let blocked = HashMap::from([(999, BarrierKind::Switch)]);
        let mapped = vec![make_mapped(
            9405,
            MappedRelationKind::Circuit,
            false,
            Some(230_000),
            LineFreq::Hz60,
            &[30],
        )];

        let (s1, s2) = run_two_stage(&lines, &blocked, &HashSet::new(), &[], &mapped);
        assert_eq!(s2.seed_collisions, 0);
        let c9405 = s1.circuits.iter().find(|c| c.circuit_id == 9405).unwrap();
        assert!(c9405.normally_open);
        assert_eq!(c9405.open_reason, Some(OpenReason::InteriorSwitch));
        assert!(!s2.circuit_grid_ids.contains_key(&9405));
        assert!(s2.line_splits.is_empty());
    }

    #[test]
    fn crossing_node_and_circuit_gap_bridge_work_in_two_stage_solver() {
        let lines = vec![
            make_line(
                10,
                Some(115_000),
                LineFreq::Hz60,
                35.95,
                -114.95,
                &[100, 101],
            ),
            make_line(
                11,
                Some(115_000),
                LineFreq::Hz60,
                47.70,
                -122.16,
                &[110, 111],
            ),
            make_line(
                40,
                Some(230_000),
                LineFreq::Hz60,
                39.95,
                -82.99,
                &[400, 777, 401],
            ),
            make_line(
                50,
                Some(138_000),
                LineFreq::Hz60,
                30.65,
                -97.70,
                &[500, 777, 501],
            ),
        ];
        let crossing = HashSet::from([777]);
        let mapped = vec![make_mapped(
            9501,
            MappedRelationKind::Circuit,
            false,
            Some(115_000),
            LineFreq::Hz60,
            &[10, 11],
        )];

        let (_s1, s2) = run_two_stage(&lines, &HashMap::new(), &crossing, &[], &mapped);
        assert_eq!(s2.seed_collisions, 0);
        let by_key: HashMap<(char, i64), &str> = s2
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 11)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 40)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 50)), Some(&"ERCOT"));
    }

    #[test]
    fn seed_anchors_to_largest_component_not_disconnected_high_voltage_stub() {
        let mut stub = make_line(100, Some(765_000), LineFreq::Hz60, -23.55, -46.63, &[1, 2]);
        stub.length_km = 0.5;
        let main_a = make_line(
            200,
            Some(500_000),
            LineFreq::Hz60,
            -23.60,
            -46.60,
            &[10, 11],
        );
        let main_b = make_line(
            201,
            Some(500_000),
            LineFreq::Hz60,
            -24.00,
            -47.00,
            &[11, 12],
        );
        let (_s1, s2) = run_two_stage(
            &[stub, main_a, main_b],
            &HashMap::new(),
            &HashSet::new(),
            &[],
            &[],
        );
        assert_eq!(s2.seed_collisions, 0);
        let by_key: HashMap<(char, i64), &str> = s2
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 200)), Some(&"ONS-SIN"));
        assert_eq!(by_key.get(&('W', 201)), Some(&"ONS-SIN"));
        assert!(!by_key.contains_key(&('W', 100)));
    }

    #[test]
    fn split_unnamed_way_never_emits_duplicate_grid_stat_ids() {
        let lines = vec![make_line(
            999,
            Some(138_000),
            LineFreq::Hz50,
            -17.7,
            177.9,
            &[1, 2, 555, 3, 4],
        )];
        let blocked = HashMap::from([(555, BarrierKind::Switch)]);
        let (_s1, s2) = run_two_stage(&lines, &blocked, &HashSet::new(), &[], &[]);
        assert_eq!(s2.stats.len(), 2);
        let unique_ids: HashSet<&str> = s2.stats.iter().map(|s| s.grid_id.as_str()).collect();
        assert!(unique_ids.contains("#999"));
        assert!(unique_ids.contains("#999-2"));
    }

    #[test]
    fn single_grid_multi_circuit_portal_and_open_circuit_on_shared_pylon() {
        let lines = vec![
            make_line(
                30,
                Some(345_000),
                LineFreq::Hz60,
                39.95,
                -82.99,
                &[499, 500],
            ),
            make_line(
                40,
                Some(345_000),
                LineFreq::Hz60,
                39.96,
                -82.98,
                &[500, 501],
            ),
            make_line(
                41,
                Some(345_000),
                LineFreq::Hz60,
                39.96,
                -82.97,
                &[500, 502],
            ),
            make_line(
                42,
                Some(345_000),
                LineFreq::Hz60,
                39.97,
                -82.97,
                &[501, 502],
            ),
            make_line(
                10,
                Some(345_000),
                LineFreq::Hz60,
                30.65,
                -97.70,
                &[100, 101],
            ),
            make_line(
                60,
                Some(345_000),
                LineFreq::Hz60,
                39.98,
                -82.96,
                &[502, 202],
            ),
            make_line(
                61,
                Some(345_000),
                LineFreq::Hz60,
                35.10,
                -90.10,
                &[202, 100],
            ),
        ];
        let mapped = vec![
            make_mapped(
                9101,
                MappedRelationKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[30],
            ),
            make_mapped(
                9102,
                MappedRelationKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[30],
            ),
            make_mapped(
                9302,
                MappedRelationKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[60],
            ),
            make_mapped(
                9303,
                MappedRelationKind::Circuit,
                true,
                Some(345_000),
                LineFreq::Hz60,
                &[60, 61],
            ),
        ];

        let (s1, s2) = run_two_stage(&lines, &HashMap::new(), &HashSet::new(), &[], &mapped);
        assert_eq!(s2.seed_collisions, 0);
        assert_eq!(s1.open_circuit_ways, 1);

        let by_key: HashMap<(char, i64), &str> = s2
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        for wid in [30, 40, 41, 42, 60] {
            assert_eq!(by_key.get(&('W', wid)), Some(&"Eastern"));
        }
        assert_eq!(by_key.get(&('W', 10)), Some(&"ERCOT"));
        assert!(!by_key.contains_key(&('W', 61)));
        assert_eq!(
            s2.circuit_grid_ids.get(&9302).map(String::as_str),
            Some("Eastern")
        );
        assert!(!s2.circuit_grid_ids.contains_key(&9303));
    }

    #[test]
    fn resolve_intra_grid_hvdc_tags_only_unambiguous_same_grid_corridors() {
        let g = |ids: &[&str]| ids.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let blocked: HashSet<i64> = [100, 200, 300, 400].into_iter().collect();
        let crossing: HashSet<i64> = HashSet::new();

        let hvdc_lines = vec![
            HvdcLine {
                osm_id: 1,
                nodes: vec![100, 101],
                start_grids: g(&["WECC"]),
                end_grids: g(&[]),
                start_transition: None,
                end_transition: Some(('W', 9001)),
            },
            HvdcLine {
                osm_id: 2,
                nodes: vec![102, 103],
                start_grids: g(&[]),
                end_grids: g(&[]),
                start_transition: Some(('W', 9001)),
                end_transition: None,
            },
            HvdcLine {
                osm_id: 3,
                nodes: vec![103, 200],
                start_grids: g(&[]),
                end_grids: g(&["WECC"]),
                start_transition: None,
                end_transition: None,
            },
            HvdcLine {
                osm_id: 4,
                nodes: vec![100, 300],
                start_grids: g(&["WECC"]),
                end_grids: g(&["Eastern"]),
                start_transition: None,
                end_transition: None,
            },
        ];

        let tagged = resolve_intra_grid_hvdc(&hvdc_lines, &blocked, &crossing);
        assert_eq!(
            tagged,
            vec![
                (1, "WECC".to_owned()),
                (2, "WECC".to_owned()),
                (3, "WECC".to_owned()),
            ]
        );
    }

    #[test]
    fn fast_stage2_matches_full_stage2_for_shared_pylons_and_coarse_substation_anchors() {
        // 1. A 6 km double-circuit shared-pylon way carrying 2 mapped circuits must NOT
        //    double-count to 12 km (and spawn a spurious unnamed grid >= 10 km) in fast Stage 2.
        // 2. A coarse substation with a lower OSM ID than its line ways must NOT hijack the
        //    unnamed grid's `#<line_osm_id>` anchor in fast Stage 2.
        let mut short_double = make_line(500, Some(230_000), LineFreq::Hz60, 10.0, 10.0, &[1, 2]);
        short_double.length_km = 6.0;
        let long_line = make_line(2000, Some(500_000), LineFreq::Hz60, 20.0, 20.0, &[10, 11]);
        let lines = vec![short_double, long_line];
        let mut coarse_sub = make_sub('W', 100, SubstationMode::Coarse, vec![(2000, Some(true))]);
        coarse_sub.max_voltage = Some(500_000);
        let subs = vec![coarse_sub];
        let circuits = vec![
            make_mapped(
                9001,
                MappedRelationKind::Circuit,
                false,
                Some(230_000),
                LineFreq::Hz60,
                &[500],
            ),
            make_mapped(
                9002,
                MappedRelationKind::Circuit,
                false,
                Some(230_000),
                LineFreq::Hz60,
                &[500],
            ),
        ];

        let s1 = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &subs, &circuits);
        let full = solve_grids_from_circuits(&s1, &lines, &[]);
        let fast = solve_grids_from_circuits(&s1, &[], &[]);

        assert_eq!(
            full.stats.len(),
            1,
            "6 km double-circuit corridor must stay below 10 km threshold in full Stage 2"
        );
        assert_eq!(
            fast.stats.len(),
            1,
            "6 km double-circuit corridor must stay below 10 km threshold in fast Stage 2"
        );
        assert_eq!(full.stats[0].grid_id, "#2000");
        assert_eq!(
            fast.stats[0].grid_id, "#2000",
            "fast Stage 2 must anchor unnamed grid to line way #2000, not coarse substation #100"
        );
    }
}
