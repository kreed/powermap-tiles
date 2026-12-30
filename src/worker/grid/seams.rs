use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use sqlx::{PgPool, Row};

use super::circuits::{
    AnomalyKind, CircuitLinkKind, CircuitSolveOutput, LineInput, SolvedCircuit, SolvedCircuitEdge,
    SolvedCircuitKind, solve_circuits,
};
use super::fetch::fetch_circuit_graph;
use super::seeds::{GRID_SEEDS, GridSeed, LineFreq, haversine_km};
use super::solve::{Stage2Topology, build_stage2_topology};

const INF_CAP: u32 = 1_000_000;

/// Geographic anchor circle for seam tracing — either a curated `GridSeed` or
/// an ad-hoc `--coord-a` / `--coord-b` `"lat,lon"` coordinate pair.
#[derive(Debug, Clone, PartialEq)]
pub struct SeamAnchor {
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub radius_km: f64,
    pub freq: LineFreq,
}

impl SeamAnchor {
    pub fn from_seed(seed: &GridSeed) -> Self {
        Self {
            label: seed.grid_id.to_owned(),
            lat: seed.lat,
            lon: seed.lon,
            radius_km: seed.radius_km,
            freq: seed.freq,
        }
    }

    pub fn parse_coord(raw: &str, radius_km: f64) -> Result<Self> {
        if !radius_km.is_finite() || radius_km <= 0.0 {
            bail!("radius_km must be a positive finite number, got {radius_km}");
        }
        let mut parts = raw.split(',');
        let lat_str = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .with_context(|| format!("expected coordinate as 'lat,lon', got '{raw}'"))?;
        let lon_str = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .with_context(|| format!("expected coordinate as 'lat,lon', got '{raw}'"))?;
        if parts.next().is_some() {
            bail!("expected coordinate as 'lat,lon', got '{raw}'");
        }
        let lat: f64 = lat_str
            .parse()
            .with_context(|| format!("invalid latitude '{lat_str}' in '{raw}'"))?;
        let lon: f64 = lon_str
            .parse()
            .with_context(|| format!("invalid longitude '{lon_str}' in '{raw}'"))?;
        if !lat.is_finite() || !(-90.0..=90.0).contains(&lat) {
            bail!("latitude out of range [-90, 90]: {lat}");
        }
        if !lon.is_finite() || !(-180.0..=180.0).contains(&lon) {
            bail!("longitude out of range [-180, 180]: {lon}");
        }
        Ok(Self {
            label: format!("({lat:.4},{lon:.4})"),
            lat,
            lon,
            radius_km,
            freq: LineFreq::Unknown,
        })
    }
}

/// Minimum haversine distance (km) from any member way of `circuit` (when `lines`
/// is populated) or from its clamped bounding box (when `lines` is empty in fast Stage 2)
/// to `(lat, lon)`.
pub(crate) fn circuit_min_dist_to_point(
    c: &SolvedCircuit,
    lines: &[LineInput],
    way_to_idx: &HashMap<i64, usize>,
    lat: f64,
    lon: f64,
) -> f64 {
    if !lines.is_empty() {
        let mut best = f64::INFINITY;
        for wid in &c.way_ids {
            if let Some(&li) = way_to_idx.get(wid) {
                let l = &lines[li];
                let d = haversine_km(lat, lon, l.lat, l.lon);
                if d < best {
                    best = d;
                }
            }
        }
        if best.is_finite() {
            return best;
        }
    }
    if c.bbox != [0.0, 0.0, 0.0, 0.0] {
        let clamped_lon = lon.clamp(c.bbox[0], c.bbox[2]);
        let clamped_lat = lat.clamp(c.bbox[1], c.bbox[3]);
        return haversine_km(lat, lon, clamped_lat, clamped_lon);
    }
    if c.lat == 0.0 && c.lon == 0.0 {
        f64::INFINITY
    } else {
        haversine_km(lat, lon, c.lat, c.lon)
    }
}

/// Match an anchor circle to the best `(root, cidx)` in the largest compatible
/// Stage 2 connected component within `anchor.radius_km`.
pub(crate) fn match_anchor_circuit(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    way_to_idx: &HashMap<i64, usize>,
    dsu: &mut super::seeds::Dsu,
    comps: &HashMap<usize, super::solve::CompAcc>,
    anchor: &SeamAnchor,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, f64, i32, f64)> = None;
    for (cidx, c) in circuit_out.circuits.iter().enumerate() {
        if !c.is_active_ac() || c.freq.conflicts_with(anchor.freq) {
            continue;
        }
        let dist = circuit_min_dist_to_point(c, lines, way_to_idx, anchor.lat, anchor.lon);
        if dist > anchor.radius_km {
            continue;
        }
        let root = dsu.find(cidx);
        let comp_km = comps.get(&root).map_or(0.0, |acc| acc.approx_km);
        let v = c.max_voltage.unwrap_or(0);
        let better = match best {
            None => true,
            Some((_, _, best_km, best_v, best_d)) => {
                comp_km > best_km
                    || (comp_km == best_km && (v > best_v || (v == best_v && dist < best_d)))
            }
        };
        if better {
            best = Some((root, cidx, comp_km, v, dist));
        }
    }
    best.map(|(root, cidx, _, _, _)| (root, cidx))
}

/// Match an anchor circle to the largest compatible Stage-2 connected component
/// within `anchor.radius_km`.
pub(crate) fn match_anchor_root(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    topo: &mut Stage2Topology<'_>,
    anchor: &SeamAnchor,
) -> Option<usize> {
    match_anchor_circuit(
        circuit_out,
        lines,
        &topo.way_to_idx,
        &mut topo.dsu,
        &topo.comps,
        anchor,
    )
    .map(|(root, _)| root)
}

#[derive(Debug, Clone, PartialEq)]
pub enum SeamElement {
    Circuit {
        circuit_id: i64,
        kind: SolvedCircuitKind,
        reason: String,
        max_voltage: Option<i32>,
        lat: f64,
        lon: f64,
        bbox: [f64; 4],
        substation: Option<(char, i64)>,
        way_ids: Vec<i64>,
    },
    Node {
        osm_id: i64,
        reason: String,
        circuit_id: Option<i64>,
        incident_ways: Vec<i64>,
        lat: f64,
        lon: f64,
    },
}

impl SeamElement {
    pub fn element_kind(&self) -> &'static str {
        match self {
            Self::Circuit { kind, .. } => match kind {
                SolvedCircuitKind::MappedCircuit | SolvedCircuitKind::SyntheticCircuit => "circuit",
                SolvedCircuitKind::SyntheticBusFine => "bus_fine",
                SolvedCircuitKind::SyntheticBusCoarse => "bus_coarse",
            },
            Self::Node { .. } => "node",
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Self::Circuit { reason, .. } | Self::Node { reason, .. } => reason,
        }
    }

    pub fn circuit_id(&self) -> Option<i64> {
        match self {
            Self::Circuit { circuit_id, .. } => Some(*circuit_id),
            Self::Node { circuit_id, .. } => *circuit_id,
        }
    }

    pub fn osm_ref(&self) -> (Option<char>, Option<i64>) {
        match self {
            Self::Circuit {
                circuit_id,
                kind,
                substation,
                way_ids,
                ..
            } => match kind {
                SolvedCircuitKind::MappedCircuit => (Some('R'), Some(*circuit_id)),
                SolvedCircuitKind::SyntheticBusFine | SolvedCircuitKind::SyntheticBusCoarse => {
                    match substation {
                        Some((t, id)) => (Some(*t), Some(*id)),
                        None => (None, None),
                    }
                }
                SolvedCircuitKind::SyntheticCircuit => {
                    (way_ids.first().map(|_| 'W'), way_ids.first().copied())
                }
            },
            Self::Node { osm_id, .. } => (Some('N'), Some(*osm_id)),
        }
    }

    pub fn coords(&self) -> (f64, f64) {
        match self {
            Self::Circuit { lat, lon, .. } | Self::Node { lat, lon, .. } => (*lat, *lon),
        }
    }

    pub fn bbox(&self) -> [f64; 4] {
        match self {
            Self::Circuit { bbox, .. } => *bbox,
            Self::Node { lat, lon, .. } => [*lon, *lat, *lon, *lat],
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeamCorridor {
    pub hops: Vec<SeamElement>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SeamCut {
    Disconnected,
    OverlappingSeeds,
    ExceedsMaxCut { lower_bound: usize },
    MinCut(Vec<SeamCorridor>),
}

#[derive(Clone, Copy)]
struct FlowEdge {
    to: u32,
    rev: u32,
    cap: u32,
    orig_cap: u32,
    is_fwd: bool,
}

struct FlowGraph {
    adj: Vec<Vec<FlowEdge>>,
}

impl FlowGraph {
    fn new(n: usize) -> Self {
        Self {
            adj: vec![Vec::new(); n],
        }
    }

    fn add_edge(&mut self, u: usize, v: usize, cap: u32) {
        let fwd_idx = self.adj[u].len() as u32;
        let rev_idx = self.adj[v].len() as u32;
        self.adj[u].push(FlowEdge {
            to: v as u32,
            rev: rev_idx,
            cap,
            orig_cap: cap,
            is_fwd: true,
        });
        self.adj[v].push(FlowEdge {
            to: u as u32,
            rev: fwd_idx,
            cap: 0,
            orig_cap: 0,
            is_fwd: false,
        });
    }
}

enum SplitKind {
    Circuit(usize),
    Edge(usize),
}

fn circuit_to_seam_element(c: &SolvedCircuit) -> SeamElement {
    let reason = match c.kind {
        SolvedCircuitKind::SyntheticBusCoarse => "coarse_substation_bridge".to_owned(),
        SolvedCircuitKind::SyntheticBusFine => "fine_substation_bus".to_owned(),
        SolvedCircuitKind::MappedCircuit => "mapped_circuit".to_owned(),
        SolvedCircuitKind::SyntheticCircuit => {
            if let Some(anom) = c.anomalies.first() {
                anom.kind.as_str().to_owned()
            } else {
                "synthetic_circuit".to_owned()
            }
        }
    };
    let substation = match (c.substation_osm_type, c.substation_osm_id) {
        (Some(t), Some(id)) => Some((t, id)),
        _ => None,
    };
    SeamElement::Circuit {
        circuit_id: c.circuit_id,
        kind: c.kind,
        reason,
        max_voltage: c.max_voltage,
        lat: c.lat,
        lon: c.lon,
        bbox: c.bbox,
        substation,
        way_ids: c.way_ids.clone(),
    }
}

fn edge_to_seam_element(
    edge: &SolvedCircuitEdge,
    circuit_out: &CircuitSolveOutput,
    cid_to_idx: &HashMap<i64, usize>,
) -> SeamElement {
    let ca = cid_to_idx
        .get(&edge.circuit_a)
        .map(|&i| &circuit_out.circuits[i]);
    let cb = cid_to_idx
        .get(&edge.circuit_b)
        .map(|&i| &circuit_out.circuits[i]);
    let (lat, lon) = match (ca, cb) {
        (Some(a), Some(b)) => ((a.lat + b.lat) / 2.0, (a.lon + b.lon) / 2.0),
        (Some(a), None) => (a.lat, a.lon),
        (None, Some(b)) => (b.lat, b.lon),
        (None, None) => (0.0, 0.0),
    };
    let mut ways = Vec::new();
    if let Some(a) = ca {
        ways.extend(a.way_ids.iter().copied());
    }
    if let Some(b) = cb {
        ways.extend(b.way_ids.iter().copied());
    }
    ways.sort_unstable();
    ways.dedup();
    SeamElement::Node {
        osm_id: edge.via_osm_id,
        reason: edge.link_kind.as_str().to_owned(),
        circuit_id: None,
        incident_ways: ways,
        lat,
        lon,
    }
}

/// If a cut hop lands on a `SyntheticCircuit` with recorded internal anomalies
/// (e.g., a voltage mismatch or operator mismatch), expand it into the exact
/// anomaly node(s) so triage points directly to the bad OSM node.
fn expand_circuit_hop(
    c: &SolvedCircuit,
    lines: &[LineInput],
    way_to_idx: &HashMap<i64, usize>,
) -> Vec<SeamElement> {
    if c.kind == SolvedCircuitKind::SyntheticCircuit && !c.anomalies.is_empty() {
        let anomaly_prio = |kind: &AnomalyKind| match kind {
            AnomalyKind::VoltageMismatch => 0u8,
            AnomalyKind::OperatorMismatch => 1u8,
            AnomalyKind::UnsplitSubstationLine => 2u8,
        };
        // Prioritize voltage mismatches > operator mismatches > unsplit substation lines,
        // ignoring placeholder entries without a real OSM node ID (`node_id <= 0`).
        let Some(best_priority) = c
            .anomalies
            .iter()
            .filter(|a| a.node_id > 0)
            .map(|a| anomaly_prio(&a.kind))
            .min()
        else {
            return vec![circuit_to_seam_element(c)];
        };

        let mut out: Vec<SeamElement> = Vec::new();
        for anom in &c.anomalies {
            if anom.node_id <= 0 || anomaly_prio(&anom.kind) != best_priority {
                continue;
            }
            let (lat_sum, lon_sum, cnt) = anom
                .incident_ways
                .iter()
                .filter_map(|wid| way_to_idx.get(wid).map(|&li| &lines[li]))
                .fold((0.0_f64, 0.0_f64, 0usize), |(la, lo, cnt), l| {
                    (la + l.lat, lo + l.lon, cnt + 1)
                });
            let (lat, lon) = if cnt > 0 {
                (lat_sum / cnt as f64, lon_sum / cnt as f64)
            } else {
                (c.lat, c.lon)
            };

            out.push(SeamElement::Node {
                osm_id: anom.node_id,
                reason: anom.kind.as_str().to_owned(),
                circuit_id: Some(c.circuit_id),
                incident_ways: anom.incident_ways.clone(),
                lat,
                lon,
            });
            if out.len() >= 3 {
                break;
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    vec![circuit_to_seam_element(c)]
}

/// Compute a weighted vertex- and edge-capacitated multi-source / multi-sink
/// minimum cut over the Stage 1 circuit graph separating `anchor_a` and `anchor_b`.
///
/// Capacities are weighted by provenance (`SyntheticBusCoarse` = 1, anomalous
/// `SyntheticCircuit` = 2, clean `SyntheticCircuit` = 5, `MappedCircuit` /
/// `SyntheticBusFine` = 20) so the cut snaps to low-confidence heuristic bridges
/// and anomalies instead of arbitrary innocent bottlenecks.
///
/// Uses iterative Dinic's algorithm (non-recursive BFS level graph + iterative
/// DFS blocking flow) for zero stack-overflow risk and millisecond runtime on
/// planet-scale circuit graphs.
pub(crate) fn find_weighted_circuit_seams(
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    topo: &mut Stage2Topology<'_>,
    root: usize,
    anchor_a: &SeamAnchor,
    anchor_b: &SeamAnchor,
    max_cut_corridors: usize,
) -> SeamCut {
    // 1. Collect active AC circuits in this colliding component.
    let mut comp_circuits: Vec<usize> = Vec::new();
    let mut global_to_local: HashMap<usize, usize> = HashMap::new();
    for (cidx, c) in circuit_out.circuits.iter().enumerate() {
        if c.is_active_ac() && topo.dsu.find(cidx) == root {
            let local = comp_circuits.len();
            global_to_local.insert(cidx, local);
            comp_circuits.push(cidx);
        }
    }
    let m = comp_circuits.len();
    if m == 0 {
        return SeamCut::Disconnected;
    }

    // 2. Identify super-source (anchor_a) and super-sink (anchor_b) circuits.
    let cid_to_idx = &topo.cid_to_idx;
    let way_to_idx = &topo.way_to_idx;

    let mut is_source = vec![false; m];
    let mut is_sink = vec![false; m];
    let mut source_count = 0usize;
    let mut sink_count = 0usize;

    for (local, &cidx) in comp_circuits.iter().enumerate() {
        let c = &circuit_out.circuits[cidx];
        if !c.freq.conflicts_with(anchor_a.freq)
            && circuit_min_dist_to_point(c, lines, way_to_idx, anchor_a.lat, anchor_a.lon)
                <= anchor_a.radius_km
        {
            is_source[local] = true;
            source_count += 1;
        }
        if !c.freq.conflicts_with(anchor_b.freq)
            && circuit_min_dist_to_point(c, lines, way_to_idx, anchor_b.lat, anchor_b.lon)
                <= anchor_b.radius_km
        {
            is_sink[local] = true;
            sink_count += 1;
        }
        if is_source[local] && is_sink[local] {
            return SeamCut::OverlappingSeeds;
        }
    }
    if source_count == 0 || sink_count == 0 {
        return SeamCut::Disconnected;
    }

    // 3. Gather synchronous AC edges inside this component.
    let mut active_edges: Vec<(usize, usize, usize)> = Vec::new(); // (edge_idx, local_a, local_b)
    for (eidx, e) in circuit_out.edges.iter().enumerate() {
        if !e.link_kind.is_conducting() {
            continue;
        }
        let (Some(&ga), Some(&gb)) = (cid_to_idx.get(&e.circuit_a), cid_to_idx.get(&e.circuit_b))
        else {
            continue;
        };
        let (Some(&la), Some(&lb)) = (global_to_local.get(&ga), global_to_local.get(&gb)) else {
            continue;
        };
        if circuit_out.circuits[ga]
            .freq
            .conflicts_with(circuit_out.circuits[gb].freq)
        {
            continue;
        }
        active_edges.push((eidx, la, lb));
    }

    // 4. Build split-vertex weighted flow graph:
    //    S = 0, T = 1
    //    circuit i:   (2 + 2*i) -> (2 + 2*i + 1)  with provenance weight
    //    shared edge: (edge_base + 2*k) -> (edge_base + 2*k + 1) with edge weight
    //      (SubstationEndpoint edges use INF_CAP since capacity is charged once on
    //       the SyntheticBusCoarse vertex!)
    let s_node = 0usize;
    let t_node = 1usize;
    let edge_base = 2 + 2 * m;
    let total_nodes = edge_base + 2 * active_edges.len();
    let mut fg = FlowGraph::new(total_nodes);
    let mut cuttable_splits: Vec<(usize, SplitKind)> = Vec::with_capacity(m + active_edges.len());

    for i in 0..m {
        let u_in = 2 + 2 * i;
        let u_out = u_in + 1;
        if is_source[i] {
            fg.add_edge(s_node, u_in, INF_CAP);
            fg.add_edge(u_in, u_out, INF_CAP);
        } else if is_sink[i] {
            fg.add_edge(u_in, u_out, INF_CAP);
            fg.add_edge(u_out, t_node, INF_CAP);
        } else {
            let c = &circuit_out.circuits[comp_circuits[i]];
            let cap = c.kind.min_cut_weight(!c.anomalies.is_empty());
            fg.add_edge(u_in, u_out, cap);
            cuttable_splits.push((u_in, SplitKind::Circuit(comp_circuits[i])));
        }
    }

    for (k, &(eidx, la, lb)) in active_edges.iter().enumerate() {
        let e = &circuit_out.edges[eidx];
        let e_in = edge_base + 2 * k;
        let e_out = e_in + 1;
        let cap = if e.link_kind == CircuitLinkKind::SubstationEndpoint {
            INF_CAP
        } else {
            e.weight.max(1)
        };
        fg.add_edge(e_in, e_out, cap);
        let a_in = 2 + 2 * la;
        let a_out = a_in + 1;
        let b_in = 2 + 2 * lb;
        let b_out = b_in + 1;
        fg.add_edge(a_out, e_in, INF_CAP);
        fg.add_edge(b_out, e_in, INF_CAP);
        fg.add_edge(e_out, a_in, INF_CAP);
        fg.add_edge(e_out, b_in, INF_CAP);
        if cap < INF_CAP {
            cuttable_splits.push((e_in, SplitKind::Edge(eidx)));
        }
    }

    // 5. Iterative Dinic's max-flow capped at `max_weight = max_cut_corridors * 20`.
    let max_weight_limit = (max_cut_corridors as u64).saturating_mul(20).max(20);
    let mut level = vec![-1_i32; total_nodes];
    let mut next_edge = vec![0usize; total_nodes];
    let mut queue = VecDeque::with_capacity(4096);
    let mut total_flow: u64 = 0;

    // Explicit DFS stack: (node, edge_idx_taken_from_parent)
    let mut stack: Vec<(usize, Option<(usize, usize)>)> = Vec::with_capacity(1024);

    loop {
        // BFS to build level graph.
        level.fill(-1);
        queue.clear();
        level[s_node] = 0;
        queue.push_back(s_node);
        while let Some(u) = queue.pop_front() {
            if u == t_node {
                continue;
            }
            let next_lvl = level[u] + 1;
            for e in &fg.adj[u] {
                let v = e.to as usize;
                if e.cap > 0 && level[v] < 0 {
                    level[v] = next_lvl;
                    queue.push_back(v);
                }
            }
        }
        if level[t_node] < 0 {
            break;
        }

        next_edge.fill(0);
        // Push blocking flows iteratively from S to T.
        loop {
            stack.clear();
            stack.push((s_node, None));
            let mut reached_t = false;

            while let Some(&(u, _)) = stack.last() {
                if u == t_node {
                    reached_t = true;
                    break;
                }
                let adj_len = fg.adj[u].len();
                let mut advanced = false;
                while next_edge[u] < adj_len {
                    let ei = next_edge[u];
                    let e = fg.adj[u][ei];
                    let v = e.to as usize;
                    if e.cap > 0 && level[v] == level[u] + 1 {
                        stack.push((v, Some((u, ei))));
                        advanced = true;
                        break;
                    }
                    next_edge[u] += 1;
                }
                if !advanced {
                    level[u] = -1;
                    stack.pop();
                    if let Some(&(parent, _)) = stack.last() {
                        next_edge[parent] += 1;
                    }
                }
            }

            if !reached_t {
                break;
            }

            let mut bottleneck = u32::MAX;
            for &(_, edge_opt) in &stack {
                if let Some((u, ei)) = edge_opt {
                    bottleneck = bottleneck.min(fg.adj[u][ei].cap);
                }
            }
            if bottleneck >= INF_CAP {
                return SeamCut::OverlappingSeeds;
            }
            for &(_, edge_opt) in &stack {
                if let Some((u, ei)) = edge_opt {
                    let v = fg.adj[u][ei].to as usize;
                    let rev = fg.adj[u][ei].rev as usize;
                    fg.adj[u][ei].cap -= bottleneck;
                    fg.adj[v][rev].cap += bottleneck;
                }
            }
            total_flow += u64::from(bottleneck);
            if total_flow > max_weight_limit {
                return SeamCut::ExceedsMaxCut {
                    lower_bound: max_cut_corridors + 1,
                };
            }
        }
    }

    if total_flow == 0 {
        return SeamCut::Disconnected;
    }

    // 6. Final residual BFS gave `level[u] >= 0` as the exact S-side reachable set (R_S).
    //    Compute T-side reachable set (R_T) via reverse residual BFS so each saturated
    //    min-cut element traces its bottleneck corridor from R_S to R_T.
    let mut in_rt = vec![false; total_nodes];
    queue.clear();
    in_rt[t_node] = true;
    queue.push_back(t_node);
    while let Some(v) = queue.pop_front() {
        for e in &fg.adj[v] {
            let u = e.to as usize;
            if !in_rt[u] && fg.adj[u][e.rev as usize].cap > 0 {
                in_rt[u] = true;
                queue.push_back(u);
            }
        }
    }

    let mut split_by_in: HashMap<usize, &SplitKind> = HashMap::with_capacity(cuttable_splits.len());
    for (u_in, kind) in &cuttable_splits {
        split_by_in.insert(*u_in, kind);
    }

    // Collect every S-side saturated cut vertex (`u_in` in R_S, `u_out` not in R_S).
    let mut s_cut_starts: Vec<(usize, u32)> = cuttable_splits
        .iter()
        .filter_map(|(u_in, _)| {
            let u_out = u_in + 1;
            if level[*u_in] >= 0 && level[u_out] < 0 {
                let w = fg.adj[*u_in]
                    .iter()
                    .find(|e| e.to as usize == u_out && e.is_fwd)
                    .map_or(1, |e| e.orig_cap);
                Some((*u_in, w))
            } else {
                None
            }
        })
        .collect();
    // Order lowest-weight (highest-suspicion) cuts first!
    s_cut_starts.sort_unstable_by_key(|&(u_in, w)| (w, u_in));

    if s_cut_starts.len() > max_cut_corridors {
        return SeamCut::ExceedsMaxCut {
            lower_bound: s_cut_starts.len(),
        };
    }

    let mut corridors = Vec::with_capacity(s_cut_starts.len());
    for (start_in, _) in s_cut_starts {
        let mut hops: Vec<SeamElement> = Vec::new();
        let mut cur = start_in;

        for _ in 0..256 {
            let next_fwd = fg.adj[cur].iter().enumerate().find_map(|(ei, e)| {
                if e.is_fwd && fg.adj[e.to as usize][e.rev as usize].cap > 0 {
                    Some((ei, e.to as usize, e.rev as usize))
                } else {
                    None
                }
            });

            let Some((_ei, next_node, rev_idx)) = next_fwd else {
                if hops.is_empty()
                    && let Some(kind) = split_by_in.get(&cur)
                {
                    append_split_hops(kind, circuit_out, lines, way_to_idx, cid_to_idx, &mut hops);
                }
                break;
            };

            // Consume 1 unit of flow so disjoint corridors do not repeat the same hop.
            fg.adj[next_node][rev_idx].cap -= 1;

            if next_node == cur + 1
                && let Some(kind) = split_by_in.get(&cur)
            {
                append_split_hops(kind, circuit_out, lines, way_to_idx, cid_to_idx, &mut hops);
            }

            cur = next_node;
            if in_rt[cur] || cur == t_node {
                break;
            }
        }

        if !hops.is_empty() {
            corridors.push(SeamCorridor { hops });
        }
    }

    SeamCut::MinCut(corridors)
}

fn append_split_hops(
    kind: &SplitKind,
    circuit_out: &CircuitSolveOutput,
    lines: &[LineInput],
    way_to_idx: &HashMap<i64, usize>,
    cid_to_idx: &HashMap<i64, usize>,
    hops: &mut Vec<SeamElement>,
) {
    match kind {
        SplitKind::Circuit(cidx) => {
            let c = &circuit_out.circuits[*cidx];
            hops.extend(expand_circuit_hop(c, lines, way_to_idx));
        }
        SplitKind::Edge(eidx) => {
            let e = &circuit_out.edges[*eidx];
            hops.push(edge_to_seam_element(e, circuit_out, cid_to_idx));
        }
    }
}

#[derive(Debug, Default)]
struct WayMeta {
    name: Option<String>,
    operator: Option<String>,
    max_voltage: Option<i32>,
}

#[derive(Debug, Default)]
struct SubMeta {
    name: Option<String>,
    operator: Option<String>,
}

fn osm_type_path(t: char) -> &'static str {
    match t {
        'N' => "node",
        'R' => "relation",
        _ => "way",
    }
}

fn fmt_kv(v: Option<i32>) -> String {
    match v {
        Some(volts) if volts >= 1_000 => format!("{}kV", volts / 1_000),
        Some(volts) => format!("{volts}V"),
        None => "?kV".to_owned(),
    }
}

/// Diagnose synchronous grid collisions by running weighted multi-source min-cuts
/// over the Stage 1 circuit graph and printing the exact suspect circuits,
/// substation buses, and anomaly nodes with OSM URLs.
pub async fn trace_grid_seams(
    pool: &PgPool,
    seed_a_filter: Option<&str>,
    seed_b_filter: Option<&str>,
    coord_a_raw: Option<&str>,
    coord_b_raw: Option<&str>,
    radius_km: f64,
    max_cut: usize,
) -> Result<()> {
    if seed_a_filter.is_some() && coord_a_raw.is_some() {
        bail!("cannot specify both --seed-a and --coord-a");
    }
    if seed_b_filter.is_some() && coord_b_raw.is_some() {
        bail!("cannot specify both --seed-b and --coord-b");
    }
    for sid in [seed_a_filter, seed_b_filter].into_iter().flatten() {
        if !GRID_SEEDS.iter().any(|s| s.grid_id == sid) {
            bail!("unknown curated grid seed '{sid}'");
        }
    }
    let parsed_coord_a = coord_a_raw
        .map(|s| SeamAnchor::parse_coord(s, radius_km))
        .transpose()?;
    let parsed_coord_b = coord_b_raw
        .map(|s| SeamAnchor::parse_coord(s, radius_km))
        .transpose()?;

    let start = Instant::now();
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for seam tracing")?;

    let graph = fetch_circuit_graph(&mut conn).await?;
    let fetch_ms = start.elapsed().as_millis();

    let circuit_out = solve_circuits(
        &graph.lines,
        &graph.blocked_nodes,
        &graph.crossing_nodes,
        &graph.substations,
        &graph.mapped_circuits,
    );
    let mut topo = build_stage2_topology(&circuit_out, &graph.lines, GRID_SEEDS);

    let mut seed_by_id: HashMap<&str, (usize, &GridSeed)> = HashMap::new();
    for (&root, list) in &topo.root_seeds {
        for &(seed, _) in list {
            seed_by_id.insert(seed.grid_id, (root, seed));
        }
    }

    let resolve_endpoint = |seed_id: Option<&str>,
                            coord: Option<SeamAnchor>,
                            topo: &mut Stage2Topology<'_>|
     -> Result<Option<(usize, SeamAnchor)>> {
        if let Some(id) = seed_id {
            let Some(&(root, seed)) = seed_by_id.get(id) else {
                bail!("seed '{id}' did not match any component in database");
            };
            Ok(Some((root, SeamAnchor::from_seed(seed))))
        } else if let Some(anchor) = coord {
            let Some(root) = match_anchor_root(&circuit_out, &graph.lines, topo, &anchor) else {
                bail!(
                    "coordinate {} matched no bulk AC circuits within {:.1} km",
                    anchor.label,
                    anchor.radius_km
                );
            };
            Ok(Some((root, anchor)))
        } else {
            Ok(None)
        }
    };

    let endpoint_a = resolve_endpoint(seed_a_filter, parsed_coord_a, &mut topo)?;
    let endpoint_b = resolve_endpoint(seed_b_filter, parsed_coord_b, &mut topo)?;

    let mut pairs: Vec<(usize, SeamAnchor, SeamAnchor, f64)> = Vec::new();
    match (endpoint_a, endpoint_b) {
        (Some((root_a, anchor_a)), Some((root_b, anchor_b))) => {
            if root_a != root_b {
                println!(
                    "Anchors {} and {} are already isolated (different components).",
                    anchor_a.label, anchor_b.label
                );
                return Ok(());
            }
            let dist = haversine_km(anchor_a.lat, anchor_a.lon, anchor_b.lat, anchor_b.lon);
            pairs.push((root_a, anchor_a, anchor_b, dist));
        }
        (Some((root, only)), None) | (None, Some((root, only))) => {
            if let Some(list) = topo.root_seeds.get(&root) {
                for &(other, _) in list {
                    if other.grid_id != only.label {
                        let dist = haversine_km(only.lat, only.lon, other.lat, other.lon);
                        pairs.push((root, only.clone(), SeamAnchor::from_seed(other), dist));
                    }
                }
            }
        }
        (None, None) => {
            for (&root, list) in &topo.root_seeds {
                if list.len() < 2 {
                    continue;
                }
                for i in 0..list.len() {
                    for j in (i + 1)..list.len() {
                        let a = list[i].0;
                        let b = list[j].0;
                        let dist = haversine_km(a.lat, a.lon, b.lat, b.lon);
                        pairs.push((
                            root,
                            SeamAnchor::from_seed(a),
                            SeamAnchor::from_seed(b),
                            dist,
                        ));
                    }
                }
            }
        }
    }

    pairs.sort_by(|x, y| x.3.total_cmp(&y.3));

    println!(
        "Loaded {} bulk lines, {} substations, and {} solved circuits in {} ms.",
        graph.lines.len(),
        graph.substations.len(),
        circuit_out.circuits.len(),
        fetch_ms
    );

    if pairs.is_empty() {
        println!("No colliding grid anchor pairs found.");
        return Ok(());
    }

    let mut results: Vec<(SeamAnchor, SeamAnchor, f64, SeamCut)> = Vec::with_capacity(pairs.len());
    let mut way_ids_needed: HashSet<i64> = HashSet::new();
    let mut sub_keys_needed: HashSet<(char, i64)> = HashSet::new();

    for (root, anchor_a, anchor_b, dist_km) in pairs {
        let cut = find_weighted_circuit_seams(
            &circuit_out,
            &graph.lines,
            &mut topo,
            root,
            &anchor_a,
            &anchor_b,
            max_cut,
        );
        if let SeamCut::MinCut(ref corridors) = cut {
            for corridor in corridors {
                for elem in &corridor.hops {
                    match elem {
                        SeamElement::Circuit {
                            substation,
                            way_ids,
                            ..
                        } => {
                            if let Some((t, id)) = substation {
                                sub_keys_needed.insert((*t, *id));
                            }
                            for &w in way_ids.iter().take(5) {
                                way_ids_needed.insert(w);
                            }
                        }
                        SeamElement::Node { incident_ways, .. } => {
                            for &w in incident_ways.iter().take(5) {
                                way_ids_needed.insert(w);
                            }
                        }
                    }
                }
            }
        }
        results.push((anchor_a, anchor_b, dist_km, cut));
    }

    let mut way_meta: HashMap<i64, WayMeta> = HashMap::new();
    if !way_ids_needed.is_empty() {
        let ids: Vec<i64> = way_ids_needed.into_iter().collect();
        let rows = sqlx::query(
            "SELECT osm_id, name, operator, max_voltage
             FROM power_line
             WHERE osm_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await
        .context("fetching metadata for cut ways")?;

        for r in rows {
            way_meta.insert(
                r.get("osm_id"),
                WayMeta {
                    name: r.get("name"),
                    operator: r.get("operator"),
                    max_voltage: r.get("max_voltage"),
                },
            );
        }
    }

    let mut sub_meta: HashMap<(char, i64), SubMeta> = HashMap::new();
    if !sub_keys_needed.is_empty() {
        let ids: Vec<i64> = sub_keys_needed.iter().map(|(_, id)| *id).collect();
        let rows = sqlx::query(
            "SELECT
                 poly.osm_type::text AS osm_type,
                 poly.osm_id,
                 pt.name,
                 pt.operator
             FROM power_polygon poly
             LEFT JOIN power_point pt
               ON pt.osm_type = poly.osm_type AND pt.osm_id = poly.osm_id
             WHERE poly.kind = 'substation'
               AND poly.osm_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await
        .context("fetching metadata for cut substations")?;

        for r in rows {
            let t_str: String = r.get("osm_type");
            if let Some(t) = t_str.chars().next() {
                let id: i64 = r.get("osm_id");
                if sub_keys_needed.contains(&(t, id)) {
                    sub_meta.insert(
                        (t, id),
                        SubMeta {
                            name: r.get("name"),
                            operator: r.get("operator"),
                        },
                    );
                }
            }
        }
    }

    for (anchor_a, anchor_b, dist_km, cut) in results {
        println!(
            "\n=== {} <-> {} ({:.0} km apart) ===",
            anchor_a.label, anchor_b.label, dist_km
        );
        match cut {
            SeamCut::Disconnected => println!("  (disconnected)"),
            SeamCut::OverlappingSeeds => println!("  (seed circles overlap)"),
            SeamCut::ExceedsMaxCut { lower_bound } => {
                println!(
                    "  weighted min-cut > {max_cut} corridors (at least {lower_bound}; broadly meshed)"
                );
            }
            SeamCut::MinCut(corridors) => {
                println!("  weighted min-cut = {} corridor(s)", corridors.len());
                for (i, corridor) in corridors.iter().enumerate() {
                    print_corridor(i + 1, corridor, &way_meta, &sub_meta);
                }
            }
        }
    }

    println!(
        "\nSeam trace complete in {} ms.",
        start.elapsed().as_millis()
    );
    Ok(())
}

fn format_seam_element(
    elem: &SeamElement,
    way_meta: &HashMap<i64, WayMeta>,
    sub_meta: &HashMap<(char, i64), SubMeta>,
) -> String {
    match elem {
        SeamElement::Circuit {
            circuit_id,
            kind,
            reason,
            max_voltage,
            lat,
            lon,
            substation,
            way_ids,
            ..
        } => match kind {
            SolvedCircuitKind::SyntheticBusCoarse | SolvedCircuitKind::SyntheticBusFine => {
                let tag = if *kind == SolvedCircuitKind::SyntheticBusCoarse {
                    "COARSE-BUS"
                } else {
                    "FINE-BUS  "
                };
                if let Some((stype, sid)) = substation {
                    let m = sub_meta.get(&(*stype, *sid));
                    let name = m.and_then(|x| x.name.as_deref()).unwrap_or("-");
                    let op = m.and_then(|x| x.operator.as_deref()).unwrap_or("-");
                    let path = osm_type_path(*stype);
                    format!(
                        "{tag} {stype}{sid} [{reason}] ({lat:.4},{lon:.4}) name={name:?} op={op:?} https://www.openstreetmap.org/{path}/{sid}"
                    )
                } else {
                    format!("{tag} circuit/{circuit_id} [{reason}] ({lat:.4},{lon:.4})")
                }
            }
            SolvedCircuitKind::MappedCircuit => {
                let kv = fmt_kv(*max_voltage);
                format!(
                    "MAPPED-CIRCUIT relation/{circuit_id} {kv} [{reason}] ({lat:.4},{lon:.4}) ways={:?} https://www.openstreetmap.org/relation/{circuit_id}",
                    &way_ids[..way_ids.len().min(4)]
                )
            }
            SolvedCircuitKind::SyntheticCircuit => {
                let first_way = way_ids.first().copied();
                let m = first_way.and_then(|w| way_meta.get(&w));
                let kv = fmt_kv(m.and_then(|x| x.max_voltage).or(*max_voltage));
                let name = m.and_then(|x| x.name.as_deref()).unwrap_or("-");
                let op = m.and_then(|x| x.operator.as_deref()).unwrap_or("-");
                let url = first_way
                    .map(|w| format!("https://www.openstreetmap.org/way/{w}"))
                    .unwrap_or_default();
                format!(
                    "SYN-CIRCUIT {circuit_id} {kv} [{reason}] ({lat:.4},{lon:.4}) name={name:?} op={op:?} ways={:?} {url}",
                    &way_ids[..way_ids.len().min(4)]
                )
            }
        },
        SeamElement::Node {
            osm_id,
            reason,
            incident_ways,
            lat,
            lon,
            ..
        } => {
            let ops: Vec<&str> = incident_ways
                .iter()
                .filter_map(|w| way_meta.get(w)?.operator.as_deref())
                .collect();
            format!(
                "NODE node/{osm_id} [{reason}] ~({lat:.4},{lon:.4}) ways={:?} ops={ops:?} https://www.openstreetmap.org/node/{osm_id}",
                &incident_ways[..incident_ways.len().min(4)]
            )
        }
    }
}

fn print_corridor(
    index: usize,
    corridor: &SeamCorridor,
    way_meta: &HashMap<i64, WayMeta>,
    sub_meta: &HashMap<(char, i64), SubMeta>,
) {
    let hops = &corridor.hops;
    if hops.len() == 1 {
        println!(
            "  [{index}] {}",
            format_seam_element(&hops[0], way_meta, sub_meta)
        );
        return;
    }
    let (la0, lo0) = hops[0].coords();
    let (la1, lo1) = hops.last().unwrap().coords();
    println!(
        "  [{index}] CORRIDOR ({} hops: ({la0:.4},{lo0:.4}) -> ({la1:.4},{lo1:.4}))",
        hops.len()
    );
    for (idx, elem) in hops.iter().enumerate() {
        let role = if idx == 0 {
            "start"
        } else if idx + 1 == hops.len() {
            "end  "
        } else {
            "via  "
        };
        println!(
            "      {role}: {}",
            format_seam_element(elem, way_meta, sub_meta)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::circuits::{
        CircuitAnomaly, MappedCircuitInput, SubstationDetail, SubstationInput, SubstationRole,
        format_voltage_pretty,
    };
    use super::*;

    fn make_line(osm_id: i64, lat: f64, lon: f64, nodes: &[i64]) -> LineInput {
        LineInput {
            osm_id,
            voltages: vec![345_000],
            max_voltage: Some(345_000),
            voltage_pretty: Some(format_voltage_pretty(345_000)),
            freq: LineFreq::Hz60,
            frequency_raw: Some("60".to_owned()),
            is_dc: false,
            normally_open: false,
            is_switchable: false,
            line_subtype: None,
            operator: None,
            length_km: 20.0,
            lat,
            lon,
            bbox: [lon - 0.05, lat - 0.05, lon + 0.05, lat + 0.05],
            nodes: nodes.to_vec(),
            in_substation: None,
            sub_spans: Vec::new(),
        }
    }

    #[test]
    fn weighted_min_cut_snaps_to_coarse_substation_instead_of_innocent_mapped_circuit() {
        // ERCOT mapped circuit 7001 -> coarse border substation W80001 -> Eastern mapped circuit 7002.
        // Because mapped circuits have weight 20 and coarse substations have weight 1,
        // weighted min-cut must uniquely pinpoint coarse substation W80001!
        let lines = vec![
            make_line(101, 30.65, -97.70, &[100, 101]),
            make_line(102, 33.00, -95.00, &[101, 102]),
            make_line(201, 39.95, -82.99, &[200, 201]),
            make_line(202, 36.00, -88.00, &[201, 202]),
        ];
        let subs = vec![SubstationInput {
            osm_type: 'W',
            osm_id: 80_001,
            name: Some("Border Coarse Sub".to_owned()),
            max_voltage: Some(345_000),
            voltage_pretty: Some("345 kV".to_owned()),
            lat: 34.50,
            lon: -91.50,
            bbox: [-91.51, 34.49, -91.49, 34.51],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Coarse,
            note: None,
            way_ends: vec![(102, Some(false)), (202, Some(false))],
        }];
        let mapped = vec![
            MappedCircuitInput {
                osm_id: 7001,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(345_000),
                voltage_pretty: Some("345 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![101, 102],
                substation_refs: vec![('W', 80_001)],
                substation_names: vec![],
            },
            MappedCircuitInput {
                osm_id: 7002,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(345_000),
                voltage_pretty: Some("345 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![201, 202],
                substation_refs: vec![('W', 80_001)],
                substation_names: vec![],
            },
        ];

        let circuit_out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &subs, &mapped);
        let mut topo = build_stage2_topology(&circuit_out, &lines, GRID_SEEDS);
        let ercot =
            SeamAnchor::from_seed(GRID_SEEDS.iter().find(|s| s.grid_id == "ERCOT").unwrap());
        let eastern =
            SeamAnchor::from_seed(GRID_SEEDS.iter().find(|s| s.grid_id == "Eastern").unwrap());
        let root = match_anchor_root(&circuit_out, &lines, &mut topo, &ercot).unwrap();
        assert_eq!(
            root,
            match_anchor_root(&circuit_out, &lines, &mut topo, &eastern).unwrap()
        );

        let cut = find_weighted_circuit_seams(
            &circuit_out,
            &lines,
            &mut topo,
            root,
            &ercot,
            &eastern,
            10,
        );
        match cut {
            SeamCut::MinCut(corridors) => {
                assert_eq!(corridors.len(), 1);
                assert_eq!(corridors[0].hops.len(), 1);
                assert!(matches!(
                    &corridors[0].hops[0],
                    SeamElement::Circuit {
                        kind: SolvedCircuitKind::SyntheticBusCoarse,
                        substation: Some(('W', 80_001)),
                        reason,
                        ..
                    } if reason == "coarse_substation_bridge"
                ));
            }
            other => panic!("expected MinCut pinpointing coarse substation, got {other:?}"),
        }
    }

    #[test]
    fn weighted_min_cut_pinpoints_voltage_mismatch_inside_synthetic_circuit() {
        // ERCOT mapped circuit 7001 -> unmapped 345 kV line 9001 meeting unmapped 230 kV
        // line 9002 at node 555 -> Eastern mapped circuit 7002.
        // Local anomaly expansion must pinpoint voltage_mismatch node 555!
        let mut line_230 = make_line(9002, 34.10, -92.00, &[201, 555, 202]);
        line_230.max_voltage = Some(230_000);
        line_230.voltages = vec![230_000];
        line_230.voltage_pretty = Some("230 kV".to_owned());
        let mut eastern_230 = make_line(201, 39.95, -82.99, &[200, 201]);
        eastern_230.max_voltage = Some(230_000);
        eastern_230.voltages = vec![230_000];
        eastern_230.voltage_pretty = Some("230 kV".to_owned());
        let lines = vec![
            make_line(101, 30.65, -97.70, &[100, 101]),
            make_line(9001, 34.00, -92.00, &[101, 555, 102]),
            line_230,
            eastern_230,
        ];
        let mapped = vec![
            MappedCircuitInput {
                osm_id: 7001,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(345_000),
                voltage_pretty: Some("345 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![101],
                substation_refs: vec![],
                substation_names: vec![],
            },
            MappedCircuitInput {
                osm_id: 7002,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: Some(230_000),
                voltage_pretty: Some("230 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                way_ids: vec![201],
                substation_refs: vec![],
                substation_names: vec![],
            },
        ];

        let circuit_out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &[], &mapped);
        let mut topo = build_stage2_topology(&circuit_out, &lines, GRID_SEEDS);
        let ercot =
            SeamAnchor::from_seed(GRID_SEEDS.iter().find(|s| s.grid_id == "ERCOT").unwrap());
        let eastern =
            SeamAnchor::from_seed(GRID_SEEDS.iter().find(|s| s.grid_id == "Eastern").unwrap());
        let root = match_anchor_root(&circuit_out, &lines, &mut topo, &ercot).unwrap();

        let cut = find_weighted_circuit_seams(
            &circuit_out,
            &lines,
            &mut topo,
            root,
            &ercot,
            &eastern,
            10,
        );
        match cut {
            SeamCut::MinCut(corridors) => {
                assert_eq!(corridors.len(), 1);
                assert!(corridors[0].hops.iter().any(|h| matches!(
                    h,
                    SeamElement::Node { osm_id: 555, reason, .. } if reason == "voltage_mismatch"
                )), "expected voltage_mismatch node 555 in seam hops: {corridors:?}");
            }
            other => panic!("expected MinCut pinpointing node 555, got {other:?}"),
        }
    }

    #[test]
    fn fast_stage2_clamped_bbox_distance_and_zero_node_anomaly_guard() {
        // Long circuit whose centroid is ~350 km away from seed (30.65, -97.70) while its
        // bounding box encloses the seed -> clamped bbox distance must be 0 km in fast Stage 2.
        let c = SolvedCircuit {
            circuit_id: -42,
            kind: SolvedCircuitKind::SyntheticCircuit,
            non_bridging: false,
            non_bridging_reason: None,
            non_bridging_via_node_id: None,
            substation_osm_type: None,
            substation_osm_id: None,
            bus_index: None,
            bus_count: None,
            max_voltage: Some(345_000),
            voltage_pretty: Some("345 kV".to_owned()),
            freq: LineFreq::Hz60,
            frequency_raw: Some("60".to_owned()),
            is_dc: false,
            length_km: 500.0,
            effective_km: 500.0,
            lat: 34.0,
            lon: -97.7,
            bbox: [-98.0, 30.0, -97.0, 38.0],
            substation_names: vec![],
            anchor_osm_id: 100,
            anchor_is_split: false,
            way_ids: vec![100],
            anomalies: vec![CircuitAnomaly {
                node_id: 0,
                kind: AnomalyKind::VoltageMismatch,
                incident_ways: vec![100],
            }],
        };
        let dist = circuit_min_dist_to_point(&c, &[], &HashMap::new(), 30.65, -97.70);
        assert!(
            dist < 1e-6,
            "expected clamped bbox distance ~0 km in fast Stage 2, got {dist}"
        );

        // Placeholder anomaly with `node_id == 0` must fall back to circuit element, never node/0.
        let hops = expand_circuit_hop(&c, &[], &HashMap::new());
        assert!(matches!(
            hops.as_slice(),
            [SeamElement::Circuit {
                circuit_id: -42,
                ..
            }]
        ));
    }

    #[test]
    fn custom_coord_anchors_bypass_interior_bottleneck() {
        // West cluster (Hoover Dam) -> 1-line interior bottleneck (Rockies, way 5001)
        // -> Front Range cluster (Denver, 39.74, -104.99) -> 2 border seams (ways 6001, 6002)
        // -> Plains cluster (Wichita, 37.69, -97.34).
        let lines = vec![
            make_line(101, 35.95, -114.95, &[10, 11]),
            make_line(5001, 38.00, -110.00, &[11, 20]),
            make_line(201, 39.74, -104.99, &[20, 21]),
            make_line(202, 39.75, -104.98, &[21, 22]),
            make_line(203, 39.73, -105.00, &[20, 23]),
            make_line(6001, 38.50, -102.50, &[22, 30]),
            make_line(6002, 37.50, -102.50, &[23, 31]),
            make_line(301, 37.69, -97.34, &[30, 32]),
            make_line(302, 37.70, -97.33, &[31, 32]),
            make_line(303, 37.68, -97.35, &[30, 31]),
        ];
        // Map each leg as a separate circuit so the graph has distinct Denver/Plains/Wichita corridors
        let mapped: Vec<MappedCircuitInput> = lines
            .iter()
            .map(|l| MappedCircuitInput {
                osm_id: l.osm_id + 10_000,
                non_bridging: false,
                non_bridging_reason: None,
                max_voltage: l.max_voltage,
                voltage_pretty: l.voltage_pretty.clone(),
                freq: l.freq,
                frequency_raw: l.frequency_raw.clone(),
                is_dc: false,
                way_ids: vec![l.osm_id],
                substation_refs: vec![],
                substation_names: vec![],
            })
            .collect();

        let circuit_out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &[], &mapped);
        let mut topo = build_stage2_topology(&circuit_out, &lines, GRID_SEEDS);
        let denver = SeamAnchor::parse_coord("39.74,-104.99", 80.0).unwrap();
        let wichita = SeamAnchor::parse_coord("37.69,-97.34", 80.0).unwrap();

        let root_a = match_anchor_root(&circuit_out, &lines, &mut topo, &denver).unwrap();
        let root_b = match_anchor_root(&circuit_out, &lines, &mut topo, &wichita).unwrap();
        assert_eq!(root_a, root_b);

        let cut = find_weighted_circuit_seams(
            &circuit_out,
            &lines,
            &mut topo,
            root_a,
            &denver,
            &wichita,
            10,
        );
        match cut {
            SeamCut::MinCut(corridors) => {
                assert_eq!(corridors.len(), 2, "expected 2 Plains seams: {corridors:?}");
                assert!(
                    !corridors.iter().any(|c| c.hops.iter().any(|h| matches!(
                        h,
                        SeamElement::Circuit {
                            circuit_id: 15_001,
                            ..
                        }
                    ))),
                    "should not cut Rockies circuit 15001"
                );
            }
            other => panic!("expected MinCut, got {other:?}"),
        }
    }

    #[test]
    fn parse_coord_validates_format_bounds_and_radius() {
        let a = SeamAnchor::parse_coord("39.74,-104.99", 80.0).unwrap();
        assert_eq!(a.label, "(39.7400,-104.9900)");
        assert!((a.lat - 39.74).abs() < 1e-9);
        assert!((a.lon - (-104.99)).abs() < 1e-9);
        assert_eq!(a.radius_km, 80.0);
        assert_eq!(a.freq, LineFreq::Unknown);

        assert!(SeamAnchor::parse_coord("39.74", 80.0).is_err());
        assert!(SeamAnchor::parse_coord("39.74,-104.99,0", 80.0).is_err());
        assert!(SeamAnchor::parse_coord("91.0,0.0", 80.0).is_err());
        assert!(SeamAnchor::parse_coord("0.0,-181.0", 80.0).is_err());
        assert!(SeamAnchor::parse_coord("NaN,0.0", 80.0).is_err());
        assert!(SeamAnchor::parse_coord("39.74,-104.99", 0.0).is_err());
    }
}
