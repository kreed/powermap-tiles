use std::collections::{HashMap, HashSet};

use tracing::warn;

use super::circuits::UNNAMED_SUBSTATION_LABEL;
use super::seams::{
    SeamAnchor, SeamCut, SeamElement, find_weighted_circuit_seams, match_anchor_circuit,
};
use super::seeds::{Dsu, GridSeed, MAX_PERSISTED_SEAM_CORRIDORS, MIN_UNNAMED_KM, haversine_km};
use super::types::*;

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

/// Pure circuit-graph Stage 2 output (shared by full Stage 2 and fast non-spatial Stage 2).
#[derive(Debug, Clone)]
pub struct GraphSolveOutput {
    pub circuit_grid_ids: HashMap<i64, String>,
    pub intertie_edges: HashSet<(i64, i64, CircuitLinkKind, i64)>,
    pub hvdc_circuits_tagged: usize,
    pub stats: Vec<GridStatRow>,
    pub seams: Vec<PersistedSeamRow>,
    pub seed_collisions: usize,
}

#[derive(Debug, Clone)]
pub struct Stage2Output {
    pub circuit_grid_ids: HashMap<i64, String>,
    pub intertie_edges: HashSet<(i64, i64, CircuitLinkKind, i64)>,
    pub hvdc_circuits_tagged: usize,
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
    pub cid_to_idx: HashMap<i64, usize>,
    pub way_to_idx: HashMap<i64, usize>,
}

/// Build the pure-circuit-graph Stage 2 connected components and seed anchors.
///
/// Works identically for full solves (`lines` populated) and fast non-spatial
/// Stage 2 solves (`lines` empty, matching anchors against persisted bboxes).
pub(crate) fn build_stage2_topology<'a>(
    circuits: &[SolvedCircuit],
    edges: &[SolvedCircuitEdge],
    lines: &[LineInput],
    seeds: &'a [GridSeed],
) -> Stage2Topology<'a> {
    let nc = circuits.len();
    let cid_to_idx: HashMap<i64, usize> = circuits
        .iter()
        .enumerate()
        .map(|(idx, c)| (c.circuit_id, idx))
        .collect();

    let mut dsu = Dsu::new(nc);
    for e in edges {
        if !e.link_kind.is_conducting() {
            continue;
        }
        let (Some(&ia), Some(&ib)) = (cid_to_idx.get(&e.circuit_a), cid_to_idx.get(&e.circuit_b))
        else {
            continue;
        };
        let ca = &circuits[ia];
        let cb = &circuits[ib];
        if !ca.is_active_ac() || !cb.is_active_ac() || ca.freq.conflicts_with(cb.freq) {
            continue;
        }
        dsu.union(ia, ib);
    }

    let comps = accumulate_components(circuits, &mut dsu);
    let way_to_idx: HashMap<i64, usize> = lines
        .iter()
        .enumerate()
        .map(|(idx, l)| (l.osm_id, idx))
        .collect();

    let mut root_seeds: HashMap<usize, Vec<(&'a GridSeed, usize)>> = HashMap::new();
    for seed in seeds {
        let anchor = SeamAnchor::from_seed(seed);
        if let Some((root, cidx)) =
            match_anchor_circuit(circuits, lines, &way_to_idx, &mut dsu, &comps, &anchor)
        {
            root_seeds.entry(root).or_default().push((seed, cidx));
        }
    }

    Stage2Topology {
        dsu,
        comps,
        root_seeds,
        cid_to_idx,
        way_to_idx,
    }
}

/// Unified component stats accumulator shared identically by full and fast Stage 2,
/// relying on Stage 1's shared-pylon de-duplicated `effective_km` per circuit.
fn accumulate_components(circuits: &[SolvedCircuit], dsu: &mut Dsu) -> HashMap<usize, CompAcc> {
    let mut comps: HashMap<usize, CompAcc> = HashMap::new();
    let mut comp_ways_seen: HashMap<usize, HashSet<i64>> = HashMap::new();
    for (cidx, c) in circuits.iter().enumerate() {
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
            anchor_is_split: true,
            anchor_voltage: -1,
            anchor_osm_id: i64::MAX,
        });
        acc.approx_km += c.effective_km;
        acc.max_voltage = acc.max_voltage.max(c.max_voltage);
        let seen = comp_ways_seen.entry(root).or_default();
        for &wid in &c.way_ids {
            if seen.insert(wid) {
                acc.way_count += 1;
            }
        }
        if has_ways {
            let better_anchor = (!c.anchor_is_split && acc.anchor_is_split)
                || (c.anchor_is_split == acc.anchor_is_split
                    && (v > acc.anchor_voltage
                        || (v == acc.anchor_voltage && c.anchor_osm_id < acc.anchor_osm_id)));
            if better_anchor {
                acc.anchor_is_split = c.anchor_is_split;
                acc.anchor_voltage = v;
                acc.anchor_osm_id = c.anchor_osm_id;
            }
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
        _ => (Some(grids[0].clone()), Some(grids)),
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
    run_grids: &[Option<String>],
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
    let mut raw: Vec<(usize, usize, Option<String>, Option<i64>)> =
        Vec::with_capacity(runs.len() + 2);
    let mut cursor = 0usize;

    for ((&(gs, ge), gid), &cid) in runs.iter().zip(run_grids.iter()).zip(run_circuits.iter()) {
        let left = gs.min(last_idx);
        let right = ge.min(last_idx);
        if left > cursor {
            raw.push((cursor, left, None, None));
        }
        if left < right {
            raw.push((left, right, gid.clone(), cid));
            cursor = right;
        }
    }
    if cursor < last_idx {
        raw.push((cursor, last_idx, None, None));
    }

    let mut merged: Vec<(usize, usize, Option<String>, Option<i64>)> =
        Vec::with_capacity(raw.len());
    for (a, b, gid, cid) in raw {
        if let Some(prev) = merged.last_mut()
            && prev.1 == a
            && prev.2 == gid
            && prev.3 == cid
        {
            prev.1 = b;
            continue;
        }
        merged.push((a, b, gid, cid));
    }

    merged
        .into_iter()
        .enumerate()
        .map(|(part_idx, (a, b, grid_id, circuit_id))| LineSplitPart {
            osm_id,
            part_idx: part_idx as i64,
            v_start: (a + 1) as i32,
            v_end: (b + 1) as i32,
            expected_npoints,
            grid_id,
            circuit_id,
        })
        .collect()
}

/// Build `LineSplitPart`s and their corresponding `'L'` `SolvedCircuitMember`s
/// for a split unmapped way from its Stage 1 runs and resolved circuit grid map.
pub(crate) fn build_split_way_parts(
    osm_id: i64,
    node_count: usize,
    runs: &[(usize, usize)],
    run_cids: &[Option<i64>],
    circuit_grid_ids: &HashMap<i64, String>,
) -> (Vec<LineSplitPart>, Vec<SolvedCircuitMember>) {
    let run_grids: Vec<Option<String>> = run_cids
        .iter()
        .map(|cid| cid.and_then(|id| circuit_grid_ids.get(&id).cloned()))
        .collect();
    let parts = partition_split_way(osm_id, node_count, runs, &run_grids, run_cids);
    let members = parts
        .iter()
        .filter_map(|p| {
            p.circuit_id.map(|cid| SolvedCircuitMember {
                circuit_id: cid,
                member_kind: 'L',
                osm_type: 'W',
                osm_id: p.osm_id,
                part_idx: p.part_idx,
            })
        })
        .collect();
    (parts, members)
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
            crate::json_escape(&row.seed_a),
            crate::json_escape(&row.seed_b),
            crate::json_escape(&row.element_kind),
            crate::json_escape(&row.reason),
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
            let _ = write!(out, ",\"l\":{}", crate::json_escape(lbl));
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

fn seam_element_label(
    elem: &SeamElement,
    circuits: &[SolvedCircuit],
    cid_to_idx: &HashMap<i64, usize>,
) -> Option<String> {
    match elem {
        SeamElement::Circuit {
            circuit_id,
            kind,
            substation,
            ..
        } => {
            if let Some(&cidx) = cid_to_idx.get(circuit_id)
                && let Some(first_sub) = circuits[cidx]
                    .substation_names
                    .iter()
                    .find(|s| !s.is_empty() && s.as_str() != UNNAMED_SUBSTATION_LABEL)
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

/// Pure circuit-graph Stage 2 solver: synchronous AC components, weighted seams,
/// intra-grid DC corridors, and intertie edge classification.
pub fn solve_circuit_graph(
    circuits: &[SolvedCircuit],
    edges: &[SolvedCircuitEdge],
    lines: &[LineInput],
    seeds: &[GridSeed],
) -> GraphSolveOutput {
    let mut topo = build_stage2_topology(circuits, edges, lines, seeds);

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
        let mut pairs: Vec<(&GridSeed, &GridSeed, f64)> = Vec::new();
        for i in 0..list.len() {
            for j in (i + 1)..list.len() {
                let (a, b) = (list[i].0, list[j].0);
                pairs.push((a, b, haversine_km(a.lat, a.lon, b.lat, b.lon)));
            }
        }
        pairs.sort_by(|x, y| x.2.total_cmp(&y.2));
        seed_collisions += list.len().saturating_sub(1);

        for (seed_a, seed_b, _) in pairs {
            let cut = find_weighted_circuit_seams(
                circuits,
                edges,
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
                                label: seam_element_label(elem, circuits, &topo.cid_to_idx),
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
                        seed_a = seed_a.grid_id,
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
    let mut root_label: HashMap<usize, String> = HashMap::new();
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
            name,
            way_count: i32::try_from(acc.way_count).unwrap_or(i32::MAX),
            approx_km: (acc.approx_km * 10.0).round() / 10.0,
            max_voltage: acc.max_voltage,
            colliding_seeds,
            seams_json,
        });
        root_label.insert(root, grid_id);
    }

    stats.sort_by(|a, b| {
        b.approx_km
            .partial_cmp(&a.approx_km)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.grid_id.cmp(&b.grid_id))
    });

    // 3. Assign scalar `grid_id` directly onto each active AC solved circuit.
    let mut circuit_grid_ids: HashMap<i64, String> = HashMap::with_capacity(circuits.len());
    for (cidx, c) in circuits.iter().enumerate() {
        if c.is_active_ac()
            && let Some(gid) = root_label.get(&topo.dsu.find(cidx))
        {
            circuit_grid_ids.insert(c.circuit_id, gid.clone());
        }
    }

    // 3b. Resolve intra-grid DC corridors and classify intertie boundary edges.
    let (hvdc_circuits_tagged, intertie_edges) = resolve_dc_grids_and_interties(
        circuits,
        edges,
        &topo.cid_to_idx,
        &mut circuit_grid_ids,
        &mut stats,
    );

    GraphSolveOutput {
        circuit_grid_ids,
        intertie_edges,
        hvdc_circuits_tagged,
        stats,
        seams: persisted_seams,
        seed_collisions,
    }
}

/// Full pure-Rust Stage 2 solve: runs `solve_circuit_graph` and projects child
/// line/substation grid memberships and split-way parts.
pub fn solve_grids_from_circuits(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    seeds: &[GridSeed],
) -> Stage2Output {
    let graph = solve_circuit_graph(&circuit_out.circuits, &circuit_out.edges, lines, seeds);
    let (memberships, line_splits, split_members) =
        project_child_memberships(circuit_out, lines, &graph.circuit_grid_ids);

    Stage2Output {
        circuit_grid_ids: graph.circuit_grid_ids,
        intertie_edges: graph.intertie_edges,
        hvdc_circuits_tagged: graph.hvdc_circuits_tagged,
        memberships,
        line_splits,
        split_members,
        stats: graph.stats,
        seams: graph.seams,
        seed_collisions: graph.seed_collisions,
    }
}

/// Pure-graph Stage 2b + 2c pass: unions active DC corridors across conducting
/// DC-to-DC edges, tags intra-grid DC corridors onto their owning AC grid, and
/// marks true interties on cross-grid boundary edges.
fn resolve_dc_grids_and_interties(
    circuits: &[SolvedCircuit],
    edges: &[SolvedCircuitEdge],
    cid_to_idx: &HashMap<i64, usize>,
    circuit_grid_ids: &mut HashMap<i64, String>,
    stats: &mut [GridStatRow],
) -> (usize, HashSet<(i64, i64, CircuitLinkKind, i64)>) {
    let nc = circuits.len();

    let mut dc_dsu = Dsu::new(nc);
    for e in edges {
        if !e.link_kind.is_conducting() {
            continue;
        }
        let (Some(&ia), Some(&ib)) = (cid_to_idx.get(&e.circuit_a), cid_to_idx.get(&e.circuit_b))
        else {
            continue;
        };
        if circuits[ia].is_active_dc() && circuits[ib].is_active_dc() {
            dc_dsu.union(ia, ib);
        }
    }

    let mut dc_corridors: HashMap<usize, Vec<usize>> = HashMap::new();
    for (idx, c) in circuits.iter().enumerate() {
        if c.is_active_dc() {
            dc_corridors.entry(dc_dsu.find(idx)).or_default().push(idx);
        }
    }

    type EdgeKey = (i64, i64, CircuitLinkKind, i64);
    type ConvEdgeEntry = (Option<char>, i64, i64, EdgeKey);
    let mut corridor_conv_edges: HashMap<usize, Vec<ConvEdgeEntry>> = HashMap::new();
    for e in edges {
        if e.link_kind != CircuitLinkKind::DcConverter {
            continue;
        }
        let (Some(&ia), Some(&ib)) = (cid_to_idx.get(&e.circuit_a), cid_to_idx.get(&e.circuit_b))
        else {
            continue;
        };
        let (dc_idx, ac_cid) = if circuits[ia].is_active_dc() && circuits[ib].is_active_ac() {
            (ia, e.circuit_b)
        } else if circuits[ib].is_active_dc() && circuits[ia].is_active_ac() {
            (ib, e.circuit_a)
        } else {
            continue;
        };
        corridor_conv_edges
            .entry(dc_dsu.find(dc_idx))
            .or_default()
            .push((
                e.via_osm_type,
                e.via_osm_id,
                ac_cid,
                (e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id),
            ));
    }

    let stats_idx_by_grid: HashMap<String, usize> = stats
        .iter()
        .enumerate()
        .map(|(idx, row)| (row.grid_id.clone(), idx))
        .collect();

    let mut hvdc_circuits_tagged = 0usize;
    let mut intertie_edges: HashSet<EdgeKey> = HashSet::new();
    let mut dc_grid_ways_seen: HashMap<usize, HashSet<i64>> = HashMap::new();
    let mut dc_added_km: Vec<f64> = vec![0.0; stats.len()];

    for (root, cidxs) in dc_corridors {
        let Some(conv_list) = corridor_conv_edges.get(&root) else {
            continue;
        };
        let mut terminals: HashMap<(Option<char>, i64), HashSet<&str>> = HashMap::new();
        for &(vt, vid, ac_cid, _) in conv_list {
            let entry = terminals.entry((vt, vid)).or_default();
            if let Some(gid) = circuit_grid_ids.get(&ac_cid) {
                entry.insert(gid.as_str());
            }
        }
        if terminals.len() < 2 {
            continue;
        }

        let mut all_grids: HashSet<&str> = HashSet::new();
        let mut common: Option<HashSet<&str>> = None;
        for term_grids in terminals.values() {
            all_grids.extend(term_grids.iter().copied());
            common = Some(match common {
                None => term_grids.clone(),
                Some(prev) => prev.intersection(term_grids).copied().collect(),
            });
        }

        if let Some(ref cset) = common
            && cset.len() == 1
        {
            let gid = (*cset.iter().next().unwrap()).to_owned();
            for &cidx in &cidxs {
                let c = &circuits[cidx];
                circuit_grid_ids.insert(c.circuit_id, gid.clone());
                hvdc_circuits_tagged += 1;

                if let Some(&sidx) = stats_idx_by_grid.get(&gid) {
                    let row = &mut stats[sidx];
                    let seen = dc_grid_ways_seen.entry(sidx).or_default();
                    let added_ways =
                        c.way_ids.iter().filter(|&&wid| seen.insert(wid)).count() as i32;
                    row.way_count = row.way_count.saturating_add(added_ways);
                    dc_added_km[sidx] += c.effective_km;
                    row.max_voltage = row.max_voltage.max(c.max_voltage);
                }
            }
        } else if all_grids.len() >= 2 {
            for &(_, _, _, edge_key) in conv_list {
                intertie_edges.insert(edge_key);
            }
        }
    }

    for (sidx, added_km) in dc_added_km.into_iter().enumerate() {
        if added_km > 0.0 {
            stats[sidx].approx_km = ((stats[sidx].approx_km + added_km) * 10.0).round() / 10.0;
        }
    }

    if hvdc_circuits_tagged > 0 {
        stats.sort_by(|a, b| {
            b.approx_km
                .partial_cmp(&a.approx_km)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.grid_id.cmp(&b.grid_id))
        });
    }

    let mut open_tie_grids: HashMap<i64, HashSet<&str>> = HashMap::new();
    let mut open_tie_edges: HashMap<i64, Vec<EdgeKey>> = HashMap::new();

    for e in edges {
        if !matches!(
            e.link_kind,
            CircuitLinkKind::AsyncTie
                | CircuitLinkKind::OpenTie
                | CircuitLinkKind::FrequencyBarrier
        ) {
            continue;
        }
        let key = (e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id);
        let ga = circuit_grid_ids.get(&e.circuit_a).map(String::as_str);
        let gb = circuit_grid_ids.get(&e.circuit_b).map(String::as_str);
        if let (Some(a), Some(b)) = (ga, gb) {
            if a != b {
                intertie_edges.insert(key);
            }
            continue;
        }
        if e.link_kind != CircuitLinkKind::OpenTie {
            continue;
        }
        let a_open = cid_to_idx
            .get(&e.circuit_a)
            .is_some_and(|&i| circuits[i].is_non_bridging());
        let b_open = cid_to_idx
            .get(&e.circuit_b)
            .is_some_and(|&i| circuits[i].is_non_bridging());
        if a_open && let Some(g) = gb {
            open_tie_grids.entry(e.circuit_a).or_default().insert(g);
            open_tie_edges.entry(e.circuit_a).or_default().push(key);
        } else if b_open && let Some(g) = ga {
            open_tie_grids.entry(e.circuit_b).or_default().insert(g);
            open_tie_edges.entry(e.circuit_b).or_default().push(key);
        }
    }
    for (open_cid, grids) in open_tie_grids {
        if grids.len() >= 2
            && let Some(keys) = open_tie_edges.get(&open_cid)
        {
            intertie_edges.extend(keys.iter().copied());
        }
    }

    (hvdc_circuits_tagged, intertie_edges)
}

/// Project child way and substation `GridMembership` rows and split-way parts
/// from solved circuits. Substation memberships are derived strictly from
/// `circuit_out.members` (`member_kind = 'S'`) minus `SolvedSubstation::is_grid_excluded()`
/// so Full Stage 2 and Fast Stage 2 share one authoritative definition.
pub fn project_child_memberships(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    circuit_grid_ids: &HashMap<i64, String>,
) -> (
    Vec<GridMembership>,
    Vec<LineSplitPart>,
    Vec<SolvedCircuitMember>,
) {
    let mut memberships: Vec<GridMembership> =
        Vec::with_capacity(lines.len() + circuit_out.substations.len());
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

        let run_cids = &circuit_out.run_circuits[rs..re];
        if run_cids.iter().all(|c| c == &run_cids[0]) {
            let grids = resolve_circuit_grid_set(run_cids[0], circuit_grid_ids);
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

        let (parts, members) = build_split_way_parts(
            l.osm_id,
            l.nodes.len(),
            &circuit_out.line_runs[rs..re],
            run_cids,
            circuit_grid_ids,
        );
        split_members.extend(members);
        line_splits.extend(parts);
    }

    let excluded_subs: HashSet<(char, i64)> = circuit_out
        .substations
        .iter()
        .filter(|s| s.is_grid_excluded())
        .map(|s| (s.osm_type, s.osm_id))
        .collect();
    let mut sub_cids: HashMap<(char, i64), Vec<i64>> = HashMap::new();
    for m in &circuit_out.members {
        if m.member_kind == 'S' {
            sub_cids
                .entry((m.osm_type, m.osm_id))
                .or_default()
                .push(m.circuit_id);
        }
    }
    let mut sub_keys: Vec<(char, i64)> = sub_cids.keys().copied().collect();
    sub_keys.sort_unstable();
    for (stype, sid) in sub_keys {
        if excluded_subs.contains(&(stype, sid)) || (stype == 'W' && way_ids_set.contains(&sid)) {
            continue;
        }
        let grids =
            resolve_circuit_grid_set(sub_cids[&(stype, sid)].iter().copied(), circuit_grid_ids);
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

#[cfg(test)]
mod tests {
    use super::super::circuits::{format_voltage_pretty, solve_circuits};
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
            non_bridging_reason: None,
            length_km: 20.0,
            lat,
            lon,
            bbox: [lon - 0.05, lat - 0.05, lon + 0.05, lat + 0.05],
            nodes: nodes.to_vec(),
            in_substation: None,
            sub_spans: Vec::new(),
        }
    }

    fn make_sub(
        osm_type: char,
        osm_id: i64,
        role: SubstationRole,
        detail: SubstationDetail,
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
            role,
            detail,
            note: (detail == SubstationDetail::Detailed)
                .then_some(SubstationSolverNote::InternalWiring),
            way_ends,
        }
    }

    fn make_mapped(
        osm_id: i64,
        non_bridging: bool,
        max_voltage: Option<i32>,
        freq: LineFreq,
        way_ids: &[i64],
    ) -> MappedCircuitInput {
        MappedCircuitInput {
            osm_id,
            non_bridging_reason: non_bridging.then_some(NonBridgingReason::TaggedOpen),
            max_voltage,
            voltage_pretty: max_voltage.map(format_voltage_pretty),
            freq,
            frequency_raw: None,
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
        let mut detailed_yard = make_sub(
            'W',
            5003,
            SubstationRole::Standard,
            SubstationDetail::Detailed,
            vec![(2, None), (3, None)],
        );
        detailed_yard.note = Some(SubstationSolverNote::InternalWiringWithBarriers);
        let subs = vec![
            make_sub(
                'W',
                5001,
                SubstationRole::Standard,
                SubstationDetail::Coarse,
                vec![(1, None), (2, None)],
            ),
            detailed_yard,
            make_sub(
                'W',
                5002,
                SubstationRole::Standard,
                SubstationDetail::Coarse,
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
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[10, 30, 31, 11],
            ),
            make_mapped(
                9002,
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
            false,
            Some(230_000),
            LineFreq::Hz60,
            &[30],
        )];

        let (s1, s2) = run_two_stage(&lines, &blocked, &HashSet::new(), &[], &mapped);
        assert_eq!(s2.seed_collisions, 0);
        let c9405 = s1.circuits.iter().find(|c| c.circuit_id == 9405).unwrap();
        assert!(c9405.is_non_bridging());
        assert_eq!(
            c9405.non_bridging_reason,
            Some(NonBridgingReason::InteriorSwitch)
        );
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
            make_mapped(9101, false, Some(345_000), LineFreq::Hz60, &[30]),
            make_mapped(9102, false, Some(345_000), LineFreq::Hz60, &[30]),
            make_mapped(9302, false, Some(345_000), LineFreq::Hz60, &[60]),
            make_mapped(9303, true, Some(345_000), LineFreq::Hz60, &[60, 61]),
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
    fn stage1_and_stage2_resolve_intra_grid_dc_inter_grid_dc_and_back_to_back_interties() {
        let mut ac_ercot = make_line(
            10,
            Some(345_000),
            LineFreq::Hz60,
            30.65,
            -97.70,
            &[1, 3, 777],
        );
        ac_ercot.length_km = 50.0;
        let mut ac_eastern = make_line(
            20,
            Some(345_000),
            LineFreq::Hz60,
            39.95,
            -82.99,
            &[777, 4, 2],
        );
        ac_eastern.length_km = 60.0;
        let mut dc_intra_a = make_line(101, Some(500_000), LineFreq::Dc, 31.0, -97.5, &[100, 101]);
        dc_intra_a.length_km = 30.0;
        let mut dc_intra_b = make_line(102, Some(500_000), LineFreq::Dc, 31.5, -97.5, &[102, 103]);
        dc_intra_b.length_km = 40.0;
        let mut dc_inter = make_line(201, Some(500_000), LineFreq::Dc, 35.0, -90.0, &[200, 201]);
        dc_inter.length_km = 100.0;

        let lines = vec![ac_ercot, ac_eastern, dc_intra_a, dc_intra_b, dc_inter];
        let blocked = HashMap::from([
            (1, BarrierKind::OpaqueConverterYard),
            (2, BarrierKind::OpaqueConverterYard),
            (777, BarrierKind::Converter),
        ]);

        let conv_ercot_a = make_sub(
            'W',
            8010,
            SubstationRole::Converter,
            SubstationDetail::Coarse,
            vec![(10, Some(true)), (101, Some(true))],
        );
        let conv_ercot_b = make_sub(
            'W',
            8011,
            SubstationRole::Converter,
            SubstationDetail::Coarse,
            vec![(10, Some(true)), (102, Some(false)), (201, Some(true))],
        );
        let conv_eastern = make_sub(
            'W',
            8020,
            SubstationRole::Converter,
            SubstationDetail::Coarse,
            vec![(20, Some(false)), (201, Some(false))],
        );
        let trans_sub = make_sub(
            'W',
            8001,
            SubstationRole::Transition,
            SubstationDetail::Coarse,
            vec![(101, Some(false)), (102, Some(true))],
        );

        let subs = vec![conv_ercot_a, conv_ercot_b, conv_eastern, trans_sub];
        let mapped = vec![make_mapped(
            9501,
            false,
            Some(500_000),
            LineFreq::Dc,
            &[101, 102],
        )];

        let (s1, s2) = run_two_stage(&lines, &blocked, &HashSet::new(), &subs, &mapped);
        assert_eq!(s2.seed_collisions, 0);
        assert_eq!(
            s2.circuit_grid_ids.get(&9501).map(String::as_str),
            Some("ERCOT")
        );
        let inter_dc_cid = s1
            .circuits
            .iter()
            .find(|c| c.is_dc() && c.way_ids == vec![201])
            .expect("unmapped inter-grid DC line must produce a DC synthetic_circuit")
            .circuit_id;
        assert!(!s2.circuit_grid_ids.contains_key(&inter_dc_cid));
        let ercot_stats = s2.stats.iter().find(|s| s.grid_id == "ERCOT").unwrap();
        assert_eq!(ercot_stats.way_count, 3);
        assert!((ercot_stats.approx_km - 120.0).abs() < 0.2);

        assert!(
            s2.intertie_edges
                .iter()
                .any(|e| e.2 == CircuitLinkKind::AsyncTie && e.3 == 777)
        );
        assert!(s2.intertie_edges.iter().any(|e| {
            e.2 == CircuitLinkKind::DcConverter && (e.0 == inter_dc_cid || e.1 == inter_dc_cid)
        }));

        // Pure circuit-graph Stage 2 (`lines = &[]`) reproduces exact same intra-grid DC + interties.
        let fast = solve_circuit_graph(&s1.circuits, &s1.edges, &[], GRID_SEEDS);
        assert_eq!(
            fast.circuit_grid_ids.get(&9501).map(String::as_str),
            Some("ERCOT")
        );
        assert_eq!(fast.intertie_edges, s2.intertie_edges);
    }

    #[test]
    fn fast_stage2_matches_full_stage2_for_shared_pylons_and_coarse_substation_anchors() {
        let mut short_double = make_line(500, Some(230_000), LineFreq::Hz60, 10.0, 10.0, &[1, 2]);
        short_double.length_km = 6.0;
        let long_line = make_line(2000, Some(500_000), LineFreq::Hz60, 20.0, 20.0, &[10, 11]);
        let lines = vec![short_double, long_line];
        let mut coarse_sub = make_sub(
            'W',
            100,
            SubstationRole::Standard,
            SubstationDetail::Coarse,
            vec![(2000, Some(true))],
        );
        coarse_sub.max_voltage = Some(500_000);
        let subs = vec![coarse_sub];
        let circuits = vec![
            make_mapped(9001, false, Some(230_000), LineFreq::Hz60, &[500]),
            make_mapped(9002, false, Some(230_000), LineFreq::Hz60, &[500]),
        ];

        let s1 = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &subs, &circuits);
        let full = solve_grids_from_circuits(&s1, &lines, &[]);
        let fast = solve_circuit_graph(&s1.circuits, &s1.edges, &[], &[]);

        assert_eq!(full.stats.len(), 1);
        assert_eq!(fast.stats.len(), 1);
        assert_eq!(full.stats[0].grid_id, "#2000");
        assert_eq!(fast.stats[0].grid_id, "#2000");
    }

    #[test]
    fn bipolar_shared_way_dc_deduplicates_km_and_unmapped_open_tie_marks_intertie() {
        let mut ac_ercot = make_line(10, Some(345_000), LineFreq::Hz60, 30.65, -97.70, &[1, 50]);
        ac_ercot.length_km = 50.0;
        let mut open_cross = make_line(30, Some(345_000), LineFreq::Hz60, 35.0, -90.0, &[50, 51]);
        open_cross.non_bridging_reason = Some(NonBridgingReason::TaggedOpen);
        open_cross.length_km = 10.0;
        let mut ac_eastern = make_line(20, Some(345_000), LineFreq::Hz60, 39.95, -82.99, &[51, 2]);
        ac_eastern.length_km = 60.0;
        let mut dc_bipolar = make_line(101, Some(500_000), LineFreq::Dc, 31.0, -97.5, &[100, 101]);
        dc_bipolar.length_km = 80.0;

        let subs = vec![
            make_sub(
                'W',
                9010,
                SubstationRole::Converter,
                SubstationDetail::Coarse,
                vec![(10, Some(true)), (101, Some(true))],
            ),
            make_sub(
                'W',
                9011,
                SubstationRole::Converter,
                SubstationDetail::Coarse,
                vec![(10, Some(true)), (101, Some(false))],
            ),
        ];
        let mapped = vec![
            make_mapped(9601, false, Some(500_000), LineFreq::Dc, &[101]),
            make_mapped(9602, false, Some(500_000), LineFreq::Dc, &[101]),
        ];

        let (s1, s2) = run_two_stage(
            &[ac_ercot, open_cross, ac_eastern, dc_bipolar],
            &HashMap::new(),
            &HashSet::new(),
            &subs,
            &mapped,
        );
        assert_eq!(s2.seed_collisions, 0);
        assert_eq!(
            s2.circuit_grid_ids.get(&9601).map(String::as_str),
            Some("ERCOT")
        );
        assert_eq!(
            s2.circuit_grid_ids.get(&9602).map(String::as_str),
            Some("ERCOT")
        );

        let ercot = s2.stats.iter().find(|s| s.grid_id == "ERCOT").unwrap();
        assert!((ercot.approx_km - 130.0).abs() < 0.2);

        let open_cid = s1
            .circuits
            .iter()
            .find(|c| c.way_ids == vec![30])
            .expect("unmapped open way 30 must produce an open synthetic circuit")
            .circuit_id;
        assert_eq!(
            s2.intertie_edges
                .iter()
                .filter(|e| e.2 == CircuitLinkKind::OpenTie && (e.0 == open_cid || e.1 == open_cid))
                .count(),
            2
        );
    }

    #[test]
    fn full_and_fast_stage2_substation_memberships_agree_for_transition_and_detailed_mapped_yards()
    {
        // Mapped ERCOT circuit 9001 (way 10) and mapped Eastern circuit 9002 (way 20)
        // WITHOUT explicit `substation_refs` touch:
        // - Transition substation W6001 (ERCOT only)
        // - Detailed BarriersPresent substation W6002 (both ERCOT and Eastern, no internal busbars)
        // - Coarse Converter substation W6003 (excluded from grid_id)
        let lines = vec![
            make_line(10, Some(345_000), LineFreq::Hz60, 30.65, -97.70, &[1, 2]),
            make_line(20, Some(345_000), LineFreq::Hz60, 39.95, -82.99, &[3, 4]),
        ];
        let mapped = vec![
            make_mapped(9001, false, Some(345_000), LineFreq::Hz60, &[10]),
            make_mapped(9002, false, Some(345_000), LineFreq::Hz60, &[20]),
        ];
        let mut detailed_no_bus = make_sub(
            'W',
            6002,
            SubstationRole::Standard,
            SubstationDetail::Detailed,
            vec![(10, Some(false)), (20, Some(true))],
        );
        detailed_no_bus.note = Some(SubstationSolverNote::BarriersPresent);

        let subs = vec![
            make_sub(
                'W',
                6001,
                SubstationRole::Transition,
                SubstationDetail::Coarse,
                vec![(10, Some(true))],
            ),
            detailed_no_bus,
            make_sub(
                'W',
                6003,
                SubstationRole::Converter,
                SubstationDetail::Coarse,
                vec![(10, Some(false)), (20, Some(true))],
            ),
        ];

        let (s1, full) = run_two_stage(&lines, &HashMap::new(), &HashSet::new(), &subs, &mapped);

        // Stage 1 `members` ('S') must include W6001 and W6002 so Stage 1 delta doesn't wipe them.
        assert!(
            s1.members
                .iter()
                .any(|m| m.member_kind == 'S' && m.osm_id == 6001 && m.circuit_id == 9001)
        );
        assert!(
            s1.members
                .iter()
                .any(|m| m.member_kind == 'S' && m.osm_id == 6002 && m.circuit_id == 9001)
        );
        assert!(
            s1.members
                .iter()
                .any(|m| m.member_kind == 'S' && m.osm_id == 6002 && m.circuit_id == 9002)
        );

        // Simulate Fast Stage 2 projection strictly from persisted `members ('S')` + `substations`.
        let fast = solve_circuit_graph(&s1.circuits, &s1.edges, &[], GRID_SEEDS);
        let excluded: HashSet<_> = s1
            .substations
            .iter()
            .filter(|s| s.is_grid_excluded())
            .map(|s| (s.osm_type, s.osm_id))
            .collect();
        let mut fast_sub_cids: HashMap<(char, i64), Vec<i64>> = HashMap::new();
        for m in &s1.members {
            if m.member_kind == 'S' {
                fast_sub_cids
                    .entry((m.osm_type, m.osm_id))
                    .or_default()
                    .push(m.circuit_id);
            }
        }
        type SubGridMap = HashMap<(char, i64), (String, Option<Vec<String>>)>;
        let mut fast_subs: SubGridMap = HashMap::new();
        for (k, cids) in fast_sub_cids {
            if excluded.contains(&k) {
                continue;
            }
            let grids = resolve_circuit_grid_set(cids, &fast.circuit_grid_ids);
            if let (Some(g), gs) = split_grid_fields(grids) {
                fast_subs.insert(k, (g, gs));
            }
        }

        let full_subs: SubGridMap = full
            .memberships
            .iter()
            .filter(|m| m.osm_id >= 6000)
            .map(|m| {
                (
                    (m.osm_type, m.osm_id),
                    (m.grid_id.clone(), m.grid_ids.clone()),
                )
            })
            .collect();

        assert_eq!(full_subs, fast_subs);
        assert_eq!(
            full_subs.get(&('W', 6001)),
            Some(&("ERCOT".to_owned(), None))
        );
        assert_eq!(
            full_subs.get(&('W', 6002)),
            Some(&(
                "ERCOT".to_owned(),
                Some(vec!["ERCOT".to_owned(), "Eastern".to_owned()])
            ))
        );
        assert!(!full_subs.contains_key(&('W', 6003)));
    }

    #[test]
    fn seam_element_label_skips_unnamed_substation_placeholder() {
        let lines = vec![
            make_line(1, Some(230_000), LineFreq::Hz60, 45.0, -122.0, &[10, 11]),
            make_line(2, Some(230_000), LineFreq::Hz60, 45.1, -122.0, &[20, 21]),
        ];
        let mut s1 = make_sub(
            'W',
            100,
            SubstationRole::Standard,
            SubstationDetail::Coarse,
            vec![(1, Some(true))],
        );
        let mut s2 = make_sub(
            'W',
            101,
            SubstationRole::Standard,
            SubstationDetail::Coarse,
            vec![(1, Some(false))],
        );
        let mut s3 = make_sub(
            'W',
            102,
            SubstationRole::Standard,
            SubstationDetail::Coarse,
            vec![(2, Some(true))],
        );
        let mut s4 = make_sub(
            'W',
            103,
            SubstationRole::Standard,
            SubstationDetail::Coarse,
            vec![(2, Some(false))],
        );
        s1.name = None;
        s2.name = None;
        s3.name = Some("Columbia Substation".to_owned());
        s4.name = None;
        let out = solve_circuits(
            &lines,
            &HashMap::new(),
            &HashSet::new(),
            &[s1, s2, s3, s4],
            &[],
        );
        let cid_to_idx: HashMap<i64, usize> = out
            .circuits
            .iter()
            .enumerate()
            .map(|(i, c)| (c.circuit_id, i))
            .collect();
        let label_for = |wid: i64| {
            let c = out
                .circuits
                .iter()
                .find(|c| c.way_ids == vec![wid])
                .unwrap();
            seam_element_label(
                &SeamElement::Circuit {
                    circuit_id: c.circuit_id,
                    kind: c.kind,
                    substation: None,
                    max_voltage: c.max_voltage,
                    way_ids: vec![wid],
                    reason: String::new(),
                    lat: 0.0,
                    lon: 0.0,
                    bbox: [0.0; 4],
                },
                &out.circuits,
                &cid_to_idx,
            )
        };
        assert_eq!(label_for(1), None);
        assert_eq!(label_for(2), Some("Columbia Substation".to_owned()));
    }
}
