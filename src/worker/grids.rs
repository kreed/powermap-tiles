use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{PgPool, Row};
use tracing::{info, warn};

/// Minimum transmission voltage (Volts) for edges in the core synchronous
/// Union-Find graph — matches the 40 kV `line` / `minor_line` threshold in
/// `flex/power.lua` and `power_line_40kv_idx`. Keeping <40 kV and untagged
/// lines in the non-bridging secondary pass avoids distribution feeders
/// bridging distinct interconnections.
const CORE_MIN_VOLTAGE: i32 = 40_000;

/// Minimum corridor length (km) for an unseeded connected component to receive
/// a deterministic `#<osm_id>` grid identifier (drops isolated substation busbar stubs).
const MIN_UNNAMED_KM: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineFreq {
    Dc,
    Traction,
    Hz50,
    Hz60,
    Mixed,
    Unknown,
}

impl LineFreq {
    pub fn conflicts_with(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Hz50, Self::Hz60) | (Self::Hz60, Self::Hz50)
        )
    }
}

/// Classify an OSM `frequency` tag value into AC grid frequency buckets.
///
/// Shared multi-frequency pylons (e.g. `50;16.7` in DACH) are classified by
/// their public-grid frequency (`Hz50`), while pure railway traction lines
/// (`16.7`, `16.67`, `25`) and DC (`0`) are excluded from the 50/60 Hz AC graph.
pub fn classify_frequency(raw: Option<&str>) -> LineFreq {
    let Some(raw) = raw else {
        return LineFreq::Unknown;
    };
    let mut has_50 = false;
    let mut has_60 = false;
    let mut has_dc = false;
    let mut has_traction = false;
    let mut any_numeric = false;

    for tok in raw.split([';', ',', '/']) {
        let s = tok.trim();
        if s.is_empty() {
            continue;
        }
        let Ok(v) = s.parse::<f64>() else {
            continue;
        };
        if !v.is_finite() {
            continue;
        }
        any_numeric = true;
        if v == 0.0 {
            has_dc = true;
        } else if (v - 50.0).abs() < 0.5 {
            has_50 = true;
        } else if (v - 60.0).abs() < 0.5 {
            has_60 = true;
        } else if (v - 16.7).abs() < 0.5 || (v - 25.0).abs() < 0.5 {
            has_traction = true;
        }
    }

    if !any_numeric {
        return LineFreq::Unknown;
    }
    if has_50 && has_60 {
        return LineFreq::Mixed;
    }
    if has_50 {
        return LineFreq::Hz50;
    }
    if has_60 {
        return LineFreq::Hz60;
    }
    if has_traction {
        return LineFreq::Traction;
    }
    if has_dc {
        return LineFreq::Dc;
    }
    LineFreq::Unknown
}

#[derive(Debug, Clone, Copy)]
pub struct GridSeed {
    pub grid_id: &'static str,
    pub name: &'static str,
    pub lat: f64,
    pub lon: f64,
    pub radius_km: f64,
    pub freq: LineFreq,
}

/// Curated geographic anchors for major synchronous AC interconnections.
/// No two seeds should belong to the same real-world synchronous grid; if two
/// seeds end up in one connected component, `compute_grids` logs the shortest
/// topological bridge path so heuristics or OSM tags can be refined.
pub const GRID_SEEDS: &[GridSeed] = &[
    // North America
    GridSeed {
        grid_id: "ERCOT",
        name: "Texas Interconnection (ERCOT)",
        lat: 30.65,
        lon: -97.70,
        radius_km: 80.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "WECC",
        name: "Western Interconnection (WECC)",
        lat: 35.95,
        lon: -114.95,
        radius_km: 80.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "Eastern",
        name: "Eastern Interconnection",
        lat: 39.95,
        lon: -82.99,
        radius_km: 80.0,
        freq: LineFreq::Hz60,
    },
    // Centered on the Trois-Rivières / Nicolet 735 kV core rather than
    // Montreal so the anchor circle stays well north of both the US border
    // (NY/VT) and Eastern/CRT 120 kV lines around Poste des Cèdres.
    GridSeed {
        grid_id: "Hydro-Quebec",
        name: "Hydro-Québec",
        lat: 46.35,
        lon: -72.55,
        radius_km: 60.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "CENACE-SIN",
        name: "Mexico SIN (CENACE)",
        lat: 19.43,
        lon: -99.13,
        radius_km: 80.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "Alaska-Railbelt",
        name: "Alaska Railbelt",
        lat: 61.22,
        lon: -149.90,
        radius_km: 60.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "HECO-Oahu",
        name: "Hawaiian Electric (Oahu)",
        lat: 21.35,
        lon: -157.95,
        radius_km: 40.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "PREPA-PR",
        name: "Puerto Rico (PREPA / LUMA)",
        lat: 18.40,
        lon: -66.10,
        radius_km: 50.0,
        freq: LineFreq::Hz60,
    },
    // Europe & Maghreb
    GridSeed {
        grid_id: "Continental-Europe",
        name: "Continental Europe (ENTSO-E)",
        lat: 50.10,
        lon: 8.68,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "Nordic",
        name: "Nordic Synchronous Area",
        lat: 59.35,
        lon: 17.95,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "NESO-GB",
        name: "Great Britain (NESO)",
        lat: 52.48,
        lon: -1.89,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "EirGrid-SONI",
        name: "All-Island Ireland (EirGrid / SONI)",
        lat: 53.35,
        lon: -6.45,
        radius_km: 60.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "Landsnet",
        name: "Iceland (Landsnet)",
        lat: 64.10,
        lon: -21.75,
        radius_km: 60.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "IPS-UPS",
        name: "IPS/UPS",
        lat: 55.75,
        lon: 37.62,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "COMELEC",
        name: "COMELEC (ONEE / Sonelgaz / STEG)",
        lat: 36.70,
        lon: 3.10,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    // Asia-Pacific & Middle East
    GridSeed {
        grid_id: "SGCC",
        name: "State Grid Corporation of China (SGCC)",
        lat: 34.75,
        lon: 113.65,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "CSG",
        name: "China Southern Power Grid (CSG)",
        lat: 23.13,
        lon: 113.26,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "SEC",
        name: "Saudi Electricity Company (SEC)",
        lat: 24.71,
        lon: 46.68,
        radius_km: 80.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "Japan-50Hz",
        name: "Eastern Japan (50 Hz)",
        lat: 35.80,
        lon: 139.85,
        radius_km: 70.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "Japan-60Hz",
        name: "Western Japan (60 Hz)",
        lat: 34.70,
        lon: 135.50,
        radius_km: 70.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "KEPCO",
        name: "South Korea (KEPCO)",
        lat: 37.45,
        lon: 127.05,
        radius_km: 60.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "Taipower",
        name: "Taiwan (Taipower)",
        lat: 24.95,
        lon: 121.30,
        radius_km: 60.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "Grid-India",
        name: "India National Grid (Grid-India)",
        lat: 28.60,
        lon: 77.20,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "AEMO-NEM",
        name: "Australia NEM (AEMO)",
        lat: -33.85,
        lon: 150.90,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "SWIS",
        name: "Western Australia SWIS (Western Power)",
        lat: -32.00,
        lon: 115.95,
        radius_km: 60.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "Transpower-NI",
        name: "New Zealand North Island (Transpower)",
        lat: -37.75,
        lon: 175.30,
        radius_km: 70.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "Transpower-SI",
        name: "New Zealand South Island (Transpower)",
        lat: -43.55,
        lon: 172.55,
        radius_km: 70.0,
        freq: LineFreq::Hz50,
    },
    // South America & Africa
    GridSeed {
        grid_id: "ONS-SIN",
        name: "Brazil SIN (ONS)",
        lat: -23.55,
        lon: -46.63,
        radius_km: 80.0,
        freq: LineFreq::Hz60,
    },
    GridSeed {
        grid_id: "CAMMESA-SADI",
        name: "Argentina / Uruguay SADI (CAMMESA)",
        lat: -34.65,
        lon: -58.55,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "CEN-SEN",
        name: "Chile SEN (CEN)",
        lat: -33.45,
        lon: -70.65,
        radius_km: 70.0,
        freq: LineFreq::Hz50,
    },
    GridSeed {
        grid_id: "SAPP",
        name: "Southern African Power Pool (SAPP)",
        lat: -26.20,
        lon: 28.05,
        radius_km: 80.0,
        freq: LineFreq::Hz50,
    },
];

pub(crate) fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6371.0_f64;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon / 2.0).sin().powi(2);
    2.0 * r * a.sqrt().asin()
}

pub(crate) struct Dsu {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl Dsu {
    pub(crate) fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    pub(crate) fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    pub(crate) fn union(&mut self, a: usize, b: usize) -> bool {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return false;
        }
        match self.rank[ra].cmp(&self.rank[rb]) {
            std::cmp::Ordering::Less => self.parent[ra] = rb,
            std::cmp::Ordering::Greater => self.parent[rb] = ra,
            std::cmp::Ordering::Equal => {
                self.parent[rb] = ra;
                self.rank[ra] += 1;
            }
        }
        true
    }
}

#[derive(Debug, Clone)]
pub struct BulkLine {
    pub osm_id: i64,
    pub max_voltage: Option<i32>,
    pub freq: LineFreq,
    pub length_km: f64,
    pub lat: f64,
    pub lon: f64,
    pub nodes: Vec<i64>,
}

#[derive(Debug, Clone)]
pub struct SubstationBridge {
    pub osm_type: char,
    pub osm_id: i64,
    /// Only coarse substations without mapped internal wiring or normally-open
    /// barriers should bridge all terminating AC lines together; detailed
    /// switchyards rely on their explicit node topology so dual-grid yards stay
    /// isolated.
    pub bridge_lines: bool,
    /// `(way_osm_id, is_start)` for each bulk line endpoint touching the
    /// substation (`None` matches all segments of an unsplit way in unit tests).
    pub way_ends: Vec<(i64, Option<bool>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EdgeReason {
    Node(i64),
    Substation(char, i64),
}

impl std::fmt::Display for EdgeReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Node(nid) => write!(f, "node/{nid}"),
            Self::Substation(t, id) => write!(f, "sub/{t}{id}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GridStatRow {
    pub grid_id: String,
    pub name: Option<String>,
    pub way_count: i32,
    pub approx_km: f64,
    pub max_voltage: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct SolveOutput {
    pub memberships: Vec<(char, i64, String)>,
    pub stats: Vec<GridStatRow>,
    pub seed_collisions: usize,
    pub freq_blocked_nodes: usize,
    pub freq_blocked_subs: usize,
}

fn has_freq_conflict(seg_indices: &[usize], lines: &[BulkLine], seg_to_line: &[usize]) -> bool {
    let mut seen_50 = false;
    let mut seen_60 = false;
    for &seg_idx in seg_indices {
        match lines[seg_to_line[seg_idx]].freq {
            LineFreq::Hz50 => seen_50 = true,
            LineFreq::Hz60 => seen_60 = true,
            LineFreq::Mixed => return true,
            _ => {}
        }
        if seen_50 && seen_60 {
            return true;
        }
    }
    false
}

pub(crate) struct CompAcc {
    pub way_count: usize,
    pub approx_km: f64,
    pub max_voltage: Option<i32>,
    pub anchor_is_split: bool,
    pub anchor_voltage: i32,
    pub anchor_osm_id: i64,
}

pub(crate) struct GridTopology<'a> {
    pub dsu: Dsu,
    pub seg_to_line: Vec<usize>,
    pub split_way_segs: HashMap<usize, Vec<usize>>,
    pub way_to_idx: HashMap<i64, usize>,
    pub node_bridges: Vec<(i64, Vec<usize>)>,
    pub sub_bridges: Vec<(char, i64, bool, Vec<usize>)>,
    pub comps: HashMap<usize, CompAcc>,
    pub root_seeds: HashMap<usize, Vec<(&'a GridSeed, usize)>>,
    pub freq_blocked_nodes: usize,
    pub freq_blocked_subs: usize,
}

pub(crate) fn build_topology<'a>(
    lines: &[BulkLine],
    blocked_nodes: &HashSet<i64>,
    crossing_nodes: &HashSet<i64>,
    substations: &[SubstationBridge],
    seeds: &'a [GridSeed],
) -> GridTopology<'a> {
    let n = lines.len();
    let mut way_to_idx: HashMap<i64, usize> = HashMap::with_capacity(n);
    for (idx, l) in lines.iter().enumerate() {
        way_to_idx.insert(l.osm_id, idx);
    }

    // Split any way that contains an interior blocked node (e.g. a mid-way
    // normally_open=yes switch or converter node) into independent electrical
    // segments so a single unsplit OSM way never bridges across an open switch.
    // Unsplit ways keep seg_idx == line_idx with zero extra cloning.
    let mut seg_to_line: Vec<usize> = (0..n).collect();
    let mut line_start_seg: Vec<Option<usize>> = vec![None; n];
    let mut line_end_seg: Vec<Option<usize>> = vec![None; n];
    let mut split_way_segs: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut node_to_lines: HashMap<i64, Vec<usize>> = HashMap::new();

    for (idx, l) in lines.iter().enumerate() {
        if l.nodes.is_empty() {
            line_start_seg[idx] = Some(idx);
            line_end_seg[idx] = Some(idx);
            continue;
        }

        let mut runs: Vec<(usize, usize, usize)> = Vec::new();
        let mut run_start: Option<usize> = None;
        for (pos, &nid) in l.nodes.iter().enumerate() {
            if blocked_nodes.contains(&nid) {
                if let Some(start) = run_start.take() {
                    let seg_idx = if runs.is_empty() {
                        idx
                    } else {
                        let s = seg_to_line.len();
                        seg_to_line.push(idx);
                        s
                    };
                    runs.push((seg_idx, start, pos));
                }
            } else if run_start.is_none() {
                run_start = Some(pos);
            }
        }
        if let Some(start) = run_start {
            let seg_idx = if runs.is_empty() {
                idx
            } else {
                let s = seg_to_line.len();
                seg_to_line.push(idx);
                s
            };
            runs.push((seg_idx, start, l.nodes.len()));
        }

        for &(seg_idx, start, end) in &runs {
            if start == 0 {
                line_start_seg[idx] = Some(seg_idx);
            }
            if end == l.nodes.len() {
                line_end_seg[idx] = Some(seg_idx);
            }
            for &nid in &l.nodes[start..end] {
                if !crossing_nodes.contains(&nid) {
                    node_to_lines.entry(nid).or_default().push(seg_idx);
                }
            }
        }

        if runs.len() >= 2 {
            split_way_segs.insert(idx, runs.into_iter().map(|(s, _, _)| s).collect());
        }
    }

    let mut dsu = Dsu::new(seg_to_line.len());
    let mut freq_blocked_nodes = 0usize;
    let mut freq_blocked_subs = 0usize;

    // Track applied bridges for on-demand BFS and min-cut diagnostics
    let mut node_bridges: Vec<(i64, Vec<usize>)> = Vec::new();
    for (nid, mut incident) in node_to_lines {
        if incident.len() < 2 {
            continue;
        }
        incident.sort_unstable();
        incident.dedup();
        if incident.len() < 2 {
            continue;
        }
        if has_freq_conflict(&incident, lines, &seg_to_line) {
            freq_blocked_nodes += 1;
            continue;
        }
        let first = incident[0];
        for &other in &incident[1..] {
            dsu.union(first, other);
        }
        node_bridges.push((nid, incident));
    }

    let mut sub_bridges: Vec<(char, i64, bool, Vec<usize>)> = Vec::with_capacity(substations.len());
    for sub in substations {
        let mut incident: Vec<usize> = Vec::with_capacity(sub.way_ends.len());
        for &(wid, is_start) in &sub.way_ends {
            let Some(&line_idx) = way_to_idx.get(&wid) else {
                continue;
            };
            match is_start {
                Some(true) => {
                    if let Some(seg) = line_start_seg[line_idx] {
                        incident.push(seg);
                    }
                }
                Some(false) => {
                    if let Some(seg) = line_end_seg[line_idx] {
                        incident.push(seg);
                    }
                }
                None => {
                    if let Some(segs) = split_way_segs.get(&line_idx) {
                        incident.extend(segs.iter().copied());
                    } else {
                        incident.push(line_idx);
                    }
                }
            }
        }
        incident.sort_unstable();
        incident.dedup();
        if incident.is_empty() {
            continue;
        }
        let mut did_bridge = false;
        if sub.bridge_lines && incident.len() >= 2 {
            if has_freq_conflict(&incident, lines, &seg_to_line) {
                freq_blocked_subs += 1;
                continue;
            }
            let first = incident[0];
            for &other in &incident[1..] {
                dsu.union(first, other);
            }
            did_bridge = true;
        }
        sub_bridges.push((sub.osm_type, sub.osm_id, did_bridge, incident));
    }

    // Aggregate per-component stats before seed matching so curated seeds anchor
    // to the largest compatible synchronous grid in their radius (rather than
    // being hijacked by a disconnected high-voltage stub or voltage typo).
    let mut comps: HashMap<usize, CompAcc> = HashMap::new();
    for (seg_idx, &line_idx) in seg_to_line.iter().enumerate() {
        let l = &lines[line_idx];
        let seg_count = split_way_segs.get(&line_idx).map_or(1, Vec::len);
        let is_split = seg_count > 1;
        let root = dsu.find(seg_idx);
        let v = l.max_voltage.unwrap_or(0);
        let acc = comps.entry(root).or_insert(CompAcc {
            way_count: 0,
            approx_km: 0.0,
            max_voltage: l.max_voltage,
            anchor_is_split: is_split,
            anchor_voltage: v,
            anchor_osm_id: l.osm_id,
        });
        acc.way_count += 1;
        acc.approx_km += l.length_km / seg_count as f64;
        acc.max_voltage = match (acc.max_voltage, l.max_voltage) {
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

    // Match curated seeds to the largest compatible component within radius_km,
    // picking the highest-voltage (tie-broken by closest) line in that component
    // as the BFS diagnostic anchor.
    let mut seed_anchors: Vec<(&GridSeed, usize)> = Vec::new();
    for seed in seeds {
        let mut best: Option<(usize, f64, i32, f64)> = None;
        for (seg_idx, &line_idx) in seg_to_line.iter().enumerate() {
            let l = &lines[line_idx];
            if l.freq.conflicts_with(seed.freq) {
                continue;
            }
            let dist = haversine_km(seed.lat, seed.lon, l.lat, l.lon);
            if dist > seed.radius_km {
                continue;
            }
            let root = dsu.find(seg_idx);
            let comp_km = comps.get(&root).map_or(0.0, |c| c.approx_km);
            let v = l.max_voltage.unwrap_or(0);
            let better = match best {
                None => true,
                Some((_, best_km, best_v, best_d)) => {
                    comp_km > best_km
                        || (comp_km == best_km && (v > best_v || (v == best_v && dist < best_d)))
                }
            };
            if better {
                best = Some((seg_idx, comp_km, v, dist));
            }
        }
        if let Some((seg_idx, _, _, _)) = best {
            seed_anchors.push((seed, seg_idx));
        }
    }

    // Group matched seeds by component root
    let mut root_seeds: HashMap<usize, Vec<(&GridSeed, usize)>> = HashMap::new();
    for &(seed, seg_idx) in &seed_anchors {
        let root = dsu.find(seg_idx);
        root_seeds.entry(root).or_default().push((seed, seg_idx));
    }

    GridTopology {
        dsu,
        seg_to_line,
        split_way_segs,
        way_to_idx,
        node_bridges,
        sub_bridges,
        comps,
        root_seeds,
        freq_blocked_nodes,
        freq_blocked_subs,
    }
}

/// Core pure-Rust synchronous grid solver (easily unit-testable without Postgres).
pub fn solve_grids(
    lines: &[BulkLine],
    blocked_nodes: &HashSet<i64>,
    crossing_nodes: &HashSet<i64>,
    substations: &[SubstationBridge],
    seeds: &[GridSeed],
) -> SolveOutput {
    let n = lines.len();
    let GridTopology {
        mut dsu,
        seg_to_line,
        split_way_segs,
        way_to_idx,
        node_bridges,
        sub_bridges,
        comps,
        root_seeds,
        freq_blocked_nodes,
        freq_blocked_subs,
    } = build_topology(lines, blocked_nodes, crossing_nodes, substations, seeds);

    // Detect & diagnose seed collisions via on-demand BFS shortest path
    let mut seed_collisions = 0usize;
    let colliding_roots: HashSet<usize> = root_seeds
        .iter()
        .filter(|(_, list)| list.len() > 1)
        .map(|(&root, _)| root)
        .collect();

    if !colliding_roots.is_empty() {
        let mut adj: HashMap<usize, Vec<(usize, EdgeReason)>> = HashMap::new();
        for (nid, incident) in &node_bridges {
            if !colliding_roots.contains(&dsu.find(incident[0])) {
                continue;
            }
            let hub = incident[0];
            for &other in &incident[1..] {
                adj.entry(hub)
                    .or_default()
                    .push((other, EdgeReason::Node(*nid)));
                adj.entry(other)
                    .or_default()
                    .push((hub, EdgeReason::Node(*nid)));
            }
        }
        for (stype, sid, did_bridge, incident) in &sub_bridges {
            if !did_bridge
                || incident.len() < 2
                || !colliding_roots.contains(&dsu.find(incident[0]))
            {
                continue;
            }
            let hub = incident[0];
            for &other in &incident[1..] {
                adj.entry(hub)
                    .or_default()
                    .push((other, EdgeReason::Substation(*stype, *sid)));
                adj.entry(other)
                    .or_default()
                    .push((hub, EdgeReason::Substation(*stype, *sid)));
            }
        }

        for &root in &colliding_roots {
            let list = &root_seeds[&root];
            let primary = list[0];
            for &other in &list[1..] {
                seed_collisions += 1;
                let (total_hops, path) =
                    bfs_shortest_path(primary.1, other.1, &adj, lines, &seg_to_line);
                warn!(
                    seed_a = primary.0.grid_id,
                    seed_b = other.0.grid_id,
                    hops = total_hops,
                    bridge_sample = %path.join(" -> "),
                    "synchronous grid seed collision detected"
                );
            }
        }
    }

    // Assign final (grid_id, display_name) to qualifying components in deterministic
    // order, disambiguating unnamed IDs if a split way anchors multiple components.
    let mut ordered_comps: Vec<(usize, CompAcc)> = comps.into_iter().collect();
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
        let (grid_id, name) = if let Some(seeds_here) = root_seeds.get(&root) {
            let s = seeds_here[0].0;
            (s.grid_id.to_owned(), Some(s.name.to_owned()))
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
            (id, None)
        } else {
            continue;
        };
        used_ids.insert(grid_id.clone());

        stats.push(GridStatRow {
            grid_id: grid_id.clone(),
            name: name.clone(),
            way_count: i32::try_from(acc.way_count).unwrap_or(i32::MAX),
            approx_km: (acc.approx_km * 10.0).round() / 10.0,
            max_voltage: acc.max_voltage,
        });
        root_label.insert(root, (grid_id, name));
    }
    stats.sort_by(|a, b| {
        b.approx_km
            .partial_cmp(&a.approx_km)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.grid_id.cmp(&b.grid_id))
    });

    // Emit bulk way memberships + unambiguous safe substation memberships.
    // A way split across an interior blocked node only receives a grid_id if
    // all of its segments belong to the same synchronous grid.
    let mut memberships: Vec<(char, i64, String)> = Vec::with_capacity(n + sub_bridges.len());
    for (idx, l) in lines.iter().enumerate() {
        let root = if let Some(segs) = split_way_segs.get(&idx) {
            let first = dsu.find(segs[0]);
            if segs.iter().all(|&s| dsu.find(s) == first) {
                first
            } else {
                continue;
            }
        } else {
            dsu.find(idx)
        };
        if let Some((grid_id, _)) = root_label.get(&root) {
            memberships.push(('W', l.osm_id, grid_id.clone()));
        }
    }

    let mut seen_subs: HashSet<(char, i64)> = HashSet::with_capacity(sub_bridges.len());
    for (stype, sid, _, incident) in &sub_bridges {
        if incident.is_empty() || !seen_subs.insert((*stype, *sid)) {
            continue;
        }
        let first_root = dsu.find(incident[0]);
        if incident.iter().all(|&i| dsu.find(i) == first_root)
            && let Some((grid_id, _)) = root_label.get(&first_root)
            && (*stype != 'W' || !way_to_idx.contains_key(sid))
        {
            memberships.push((*stype, *sid, grid_id.clone()));
        }
    }

    SolveOutput {
        memberships,
        stats,
        seed_collisions,
        freq_blocked_nodes,
        freq_blocked_subs,
    }
}

fn bfs_shortest_path(
    start: usize,
    goal: usize,
    adj: &HashMap<usize, Vec<(usize, EdgeReason)>>,
    lines: &[BulkLine],
    seg_to_line: &[usize],
) -> (usize, Vec<String>) {
    let mut prev: HashMap<usize, (usize, EdgeReason)> = HashMap::new();
    let mut queue = VecDeque::new();
    queue.push_back(start);
    prev.insert(start, (start, EdgeReason::Node(0)));

    while let Some(cur) = queue.pop_front() {
        if cur == goal {
            break;
        }
        if let Some(neighbors) = adj.get(&cur) {
            for (next, reason) in neighbors {
                if !prev.contains_key(next) {
                    prev.insert(*next, (cur, reason.clone()));
                    queue.push_back(*next);
                }
            }
        }
    }

    if !prev.contains_key(&goal) {
        return (0, vec!["(no path found)".to_owned()]);
    }

    let mut hops: Vec<(usize, Option<EdgeReason>)> = Vec::new();
    let mut cur = goal;
    while cur != start {
        let (p, reason) = &prev[&cur];
        hops.push((cur, Some(reason.clone())));
        cur = *p;
    }
    hops.push((start, None));
    hops.reverse();

    let total = hops.len();
    let total_hops = total.saturating_sub(1);
    let fmt_hop = |(idx, reason): &(usize, Option<EdgeReason>)| {
        let l = &lines[seg_to_line[*idx]];
        match reason {
            Some(r) => format!("-[{r}]-> way/{}({:.3},{:.3})", l.osm_id, l.lat, l.lon),
            None => format!("way/{}({:.3},{:.3})", l.osm_id, l.lat, l.lon),
        }
    };

    let sample = if total <= 16 {
        hops.iter().map(fmt_hop).collect()
    } else {
        let mut out: Vec<String> = hops[..4].iter().map(fmt_hop).collect();
        out.push(format!("...({} hops)...", total - 12));
        let mid = total / 2;
        out.extend(hops[mid - 2..mid + 2].iter().map(fmt_hop));
        out.push("...".to_owned());
        out.extend(hops[total - 4..].iter().map(fmt_hop));
        out
    };
    (total_hops, sample)
}

#[derive(Debug, Clone, Copy)]
pub struct GridRunSummary {
    pub grids: usize,
    pub members: usize,
    pub collisions: usize,
    pub elapsed_ms: u64,
}

fn copy_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

pub(crate) struct GridGraph {
    pub lines: Vec<BulkLine>,
    pub blocked_nodes: HashSet<i64>,
    pub crossing_nodes: HashSet<i64>,
    pub substations: Vec<SubstationBridge>,
}

pub(crate) async fn fetch_grid_graph(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<GridGraph> {
    let has_slim_ways: bool =
        sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking planet_osm_ways")?;

    // 1. Materialize converter points, normally-open switches, line_management=cross
    //    towers, converter substation yards, and HVDC-adjacent substations once in a
    //    single scan of power_point using tiny point/endpoint-driven spatial probes.
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_barrier_pts, tmp_conv_polys, tmp_dc_subs,
                              power_grid_membership_stage, power_grid_stats_stage;

         CREATE TEMP TABLE tmp_barrier_pts AS
         SELECT
             osm_type,
             osm_id,
             kind,
             (
                 kind = 'converter'
                 OR (osm_type = 'N' AND kind = 'switch' AND normally_open)
             ) AS is_barrier,
             (
                 osm_type = 'N'
                 AND line_management IS NOT NULL
                 AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
             ) AS is_crossing,
             geom
         FROM power_point
         WHERE kind = 'converter'
            OR (osm_type = 'N' AND kind = 'switch' AND normally_open)
            OR (
                osm_type = 'N'
                AND line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
            );
         CREATE INDEX ON tmp_barrier_pts USING gist (geom);
         ANALYZE tmp_barrier_pts;

         CREATE TEMP TABLE tmp_conv_polys AS
         SELECT poly.osm_type, poly.osm_id, poly.geom
         FROM power_polygon poly
         WHERE poly.kind = 'substation'
           AND COALESCE(poly.substation, '') = 'converter'
         UNION
         SELECT poly.osm_type, poly.osm_id, poly.geom
         FROM tmp_barrier_pts c
         JOIN power_polygon poly
           ON poly.kind = 'substation'
          AND ST_DWithin(poly.geom, c.geom, 30)
         WHERE c.kind = 'converter';
         CREATE INDEX ON tmp_conv_polys USING gist (geom);
         CREATE INDEX ON tmp_conv_polys (osm_type, osm_id);
         ANALYZE tmp_conv_polys;

         CREATE TEMP TABLE tmp_dc_subs AS
         WITH dc_endpoints AS MATERIALIZED (
             SELECT ST_StartPoint(geom) AS pt
             FROM power_line
             WHERE is_dc AND NOT disused AND NOT construction
             UNION ALL
             SELECT ST_EndPoint(geom) AS pt
             FROM power_line
             WHERE is_dc AND NOT disused AND NOT construction
         )
         SELECT DISTINCT poly.osm_type, poly.osm_id
         FROM dc_endpoints dc
         JOIN power_polygon poly
           ON poly.kind = 'substation'
          AND NOT poly.disused
          AND NOT poly.construction
          AND ST_DWithin(poly.geom, dc.pt, 30);
         CREATE INDEX ON tmp_dc_subs (osm_type, osm_id);
         ANALYZE tmp_dc_subs;",
    )
    .execute(&mut **conn)
    .await
    .context("materializing converter and HVDC barrier temp tables")?;

    // Collect converter nodes, normally-open switch nodes, ANY node (tagged
    // power_point OR untagged way vertex) inside converter substation yards, and
    // nodes on multi-system (semicolon-separated transmission_system, e.g.
    // ERCOT;SPP) shared-pylon lines so diverging single-circuit legs never merge
    // across a split tower.
    let blocked_node_rows: Vec<i64> = if has_slim_ways {
        sqlx::query_scalar(
            "SELECT osm_id FROM tmp_barrier_pts WHERE osm_type = 'N' AND is_barrier
             UNION
             SELECT pt.osm_id
             FROM tmp_conv_polys cp
             JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
             WHERE pt.osm_type = 'N'
             UNION
             SELECT w.nodes[(dp).path[1]]
             FROM tmp_conv_polys cp
             JOIN power_line l
               ON l.kind IN ('line', 'cable')
              AND NOT l.is_dc
              AND NOT l.disused
              AND NOT l.construction
              AND NOT l.normally_open
              AND l.max_voltage >= $1
              AND ST_Intersects(cp.geom, l.geom)
             JOIN planet_osm_ways w ON w.id = l.osm_id
             CROSS JOIN LATERAL ST_DumpPoints(l.geom) AS dp
             WHERE ST_Intersects(cp.geom, (dp).geom)
               AND w.nodes[(dp).path[1]] IS NOT NULL
             UNION
             SELECT unnest(w.nodes)
             FROM power_line l
             JOIN planet_osm_ways w ON w.id = l.osm_id
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.disused
               AND NOT l.construction
               AND l.transmission_system IS NOT NULL
               AND position(';' in l.transmission_system) > 0",
        )
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching converter barrier node IDs")?
    } else {
        sqlx::query_scalar(
            "SELECT osm_id FROM tmp_barrier_pts WHERE osm_type = 'N' AND is_barrier
             UNION
             SELECT pt.osm_id
             FROM tmp_conv_polys cp
             JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
             WHERE pt.osm_type = 'N'
             UNION
             SELECT ((round(ST_X(pt) / 5.0)::bigint) << 32)
                 | (round(ST_Y(pt) / 5.0)::bigint & x'ffffffff'::bigint)
             FROM (
                 SELECT ST_StartPoint(l.geom) AS pt
                 FROM power_line l
                 WHERE l.kind IN ('line', 'cable')
                   AND NOT l.disused
                   AND NOT l.construction
                   AND l.transmission_system IS NOT NULL
                   AND position(';' in l.transmission_system) > 0
                 UNION ALL
                 SELECT ST_EndPoint(l.geom) AS pt
                 FROM power_line l
                 WHERE l.kind IN ('line', 'cable')
                   AND NOT l.disused
                   AND NOT l.construction
                   AND l.transmission_system IS NOT NULL
                   AND position(';' in l.transmission_system) > 0
             ) ms_pts",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching converter barrier node IDs")?
    };
    let blocked_nodes: HashSet<i64> = blocked_node_rows.into_iter().collect();

    let crossing_node_rows: Vec<i64> = if has_slim_ways {
        sqlx::query_scalar("SELECT osm_id FROM tmp_barrier_pts WHERE is_crossing")
            .fetch_all(&mut **conn)
            .await
            .context("fetching line_management=cross node IDs")?
    } else {
        sqlx::query_scalar(
            "SELECT ((round(ST_X(geom) / 5.0)::bigint) << 32)
                 | (round(ST_Y(geom) / 5.0)::bigint & x'ffffffff'::bigint)
             FROM tmp_barrier_pts
             WHERE is_crossing",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching line_management=cross node IDs")?
    };
    let crossing_nodes: HashSet<i64> = crossing_node_rows.into_iter().collect();

    // 2. Fetch core AC transmission lines (>=40 kV), excluding normally-open
    //    tie lines, busbars/bays, and short internal jumpers inside converter yards.
    let line_rows = if has_slim_ways {
        sqlx::query(
            "SELECT
                 l.osm_id,
                 l.max_voltage,
                 l.frequency,
                 ST_Length(l.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(l.geom), 4326)))) / 1000.0 AS length_km,
                 ST_X(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lon,
                 ST_Y(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lat,
                 w.nodes
             FROM power_line l
             LEFT JOIN planet_osm_ways w ON w.id = l.osm_id
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc
               AND NOT l.disused
               AND NOT l.construction
               AND NOT l.normally_open
               AND l.max_voltage >= $1
               AND NOT EXISTS (
                   SELECT 1 FROM tmp_conv_polys cp
                   WHERE ST_Intersects(cp.geom, l.geom)
                     AND (
                         ST_Within(l.geom, ST_Buffer(cp.geom, 10))
                         OR COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
                     )
               )",
        )
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching AC bulk lines with planet_osm_ways")?
    } else {
        sqlx::query(
            "SELECT
                 l.osm_id,
                 l.max_voltage,
                 l.frequency,
                 ST_Length(l.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(l.geom), 4326)))) / 1000.0 AS length_km,
                 ST_X(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lon,
                 ST_Y(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lat,
                 ARRAY[
                     ((round(ST_X(ST_StartPoint(l.geom)) / 5.0)::bigint) << 32)
                         | (round(ST_Y(ST_StartPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint),
                     ((round(ST_X(ST_EndPoint(l.geom)) / 5.0)::bigint) << 32)
                         | (round(ST_Y(ST_EndPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint)
                 ] AS nodes
             FROM power_line l
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc
               AND NOT l.disused
               AND NOT l.construction
               AND NOT l.normally_open
               AND l.max_voltage >= $1
               AND NOT EXISTS (
                   SELECT 1 FROM tmp_conv_polys cp
                   WHERE ST_Intersects(cp.geom, l.geom)
                     AND (
                         ST_Within(l.geom, ST_Buffer(cp.geom, 10))
                         OR COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
                     )
               )",
        )
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching AC bulk lines with geometry endpoint fallback")?
    };

    let mut lines: Vec<BulkLine> = Vec::with_capacity(line_rows.len());
    for r in line_rows {
        let freq = classify_frequency(r.get::<Option<&str>, _>("frequency"));
        if matches!(freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed) {
            continue;
        }
        let nodes: Vec<i64> = r.get::<Option<Vec<i64>>, _>("nodes").unwrap_or_default();
        lines.push(BulkLine {
            osm_id: r.get("osm_id"),
            max_voltage: r.get("max_voltage"),
            freq,
            length_km: r.get::<Option<f64>, _>("length_km").unwrap_or(0.0).max(0.0),
            lat: r.get::<Option<f64>, _>("lat").unwrap_or(0.0),
            lon: r.get::<Option<f64>, _>("lon").unwrap_or(0.0),
            nodes,
        });
    }

    // 3. Fetch safe AC substation polygons touching >=40 kV AC endpoints.
    //    Probe power_polygon from line start/end points (tiny 30m bboxes instead of
    //    full line bboxes), and disable coarse polygon bridging whenever a yard has
    //    mapped internal wiring (any active line/cable with both endpoints inside the
    //    polygon, or any intersecting busbar/bay) or any normally-open barrier.
    let sub_rows = sqlx::query(
        "WITH bulk_endpoints AS (
             SELECT l.osm_id, true AS is_start, ST_StartPoint(l.geom) AS pt
             FROM power_line l
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc
               AND NOT l.disused
               AND NOT l.construction
               AND NOT l.normally_open
               AND l.max_voltage >= $1
             UNION ALL
             SELECT l.osm_id, false AS is_start, ST_EndPoint(l.geom) AS pt
             FROM power_line l
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc
               AND NOT l.disused
               AND NOT l.construction
               AND NOT l.normally_open
               AND l.max_voltage >= $1
         ),
         sub_hits AS (
             SELECT
                 poly.osm_type,
                 poly.osm_id,
                 poly.geom,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start) AS way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start) AS way_is_start
             FROM bulk_endpoints e
             JOIN power_polygon poly
               ON poly.kind = 'substation'
              AND NOT poly.disused
              AND NOT poly.construction
              AND COALESCE(poly.substation, '') NOT IN ('converter', 'traction', 'transition')
              AND ST_DWithin(poly.geom, e.pt, 15)
             WHERE NOT EXISTS (
                 SELECT 1 FROM tmp_conv_polys cp
                 WHERE cp.osm_type = poly.osm_type AND cp.osm_id = poly.osm_id
             )
               AND NOT EXISTS (
                 SELECT 1 FROM tmp_dc_subs ds
                 WHERE ds.osm_type = poly.osm_type AND ds.osm_id = poly.osm_id
             )
             GROUP BY poly.osm_type, poly.osm_id, poly.geom
         )
         SELECT
             s.osm_type::text AS osm_type,
             s.osm_id,
             NOT EXISTS (
                 SELECT 1 FROM power_line b
                 WHERE b.kind IN ('line', 'cable')
                   AND NOT b.disused
                   AND NOT b.construction
                   AND ST_Intersects(s.geom, b.geom)
                   AND (
                       COALESCE(b.line_subtype, '') IN ('busbar', 'bay')
                       OR b.normally_open
                       OR (
                           ST_Covers(s.geom, ST_StartPoint(b.geom))
                           AND ST_Covers(s.geom, ST_EndPoint(b.geom))
                       )
                   )
             )
             AND NOT EXISTS (
                 SELECT 1 FROM tmp_barrier_pts sw
                 WHERE sw.kind = 'switch'
                   AND sw.is_barrier
                   AND ST_Intersects(s.geom, sw.geom)
             ) AS bridge_lines,
             s.way_ids,
             s.way_is_start
         FROM sub_hits s",
    )
    .bind(CORE_MIN_VOLTAGE)
    .fetch_all(&mut **conn)
    .await
    .context("fetching safe substation busbar bridges")?;

    let mut substations: Vec<SubstationBridge> = Vec::with_capacity(sub_rows.len());
    for r in sub_rows {
        let osm_type_str: String = r.get("osm_type");
        let Some(osm_type) = osm_type_str.chars().next() else {
            continue;
        };
        let way_ids: Vec<i64> = r.get("way_ids");
        let way_is_start: Vec<bool> = r.get("way_is_start");
        let way_ends: Vec<(i64, Option<bool>)> = way_ids
            .into_iter()
            .zip(way_is_start)
            .map(|(w, s)| (w, Some(s)))
            .collect();
        substations.push(SubstationBridge {
            osm_type,
            osm_id: r.get("osm_id"),
            bridge_lines: r.get("bridge_lines"),
            way_ends,
        });
    }

    Ok(GridGraph {
        lines,
        blocked_nodes,
        crossing_nodes,
        substations,
    })
}

/// Compute synchronous AC grid membership from live PostGIS tables and
/// atomically diff-upsert `power_grid_membership` and `power_grid_stats`
/// without taking ACCESS EXCLUSIVE locks on Martin's read tables.
pub async fn compute_and_store_grids(pool: &PgPool) -> Result<GridRunSummary> {
    let start = Instant::now();

    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for grid computation")?;

    let GridGraph {
        lines,
        blocked_nodes,
        crossing_nodes,
        substations,
    } = fetch_grid_graph(&mut conn).await?;

    let fetch_ms = start.elapsed().as_millis();
    let solve_start = Instant::now();
    let mut solved = solve_grids(
        &lines,
        &blocked_nodes,
        &crossing_nodes,
        &substations,
        GRID_SEEDS,
    );
    let solve_ms = solve_start.elapsed().as_millis();

    // 4. Stage memberships & stats, attach secondary features (<40 kV / untagged
    //    lines, plants, point substations/generators) in SQL without letting them bridge
    //    distinct transmission grids, then diff-upsert.
    sqlx::raw_sql(
        "CREATE TEMP TABLE power_grid_membership_stage (
             osm_type char(1) NOT NULL,
             osm_id   bigint NOT NULL,
             grid_id  text NOT NULL,
             PRIMARY KEY (osm_type, osm_id)
         );
         CREATE TEMP TABLE power_grid_stats_stage (
             grid_id     text PRIMARY KEY,
             name        text,
             way_count   integer NOT NULL,
             approx_km   double precision NOT NULL,
             max_voltage integer
         );",
    )
    .execute(&mut *conn)
    .await
    .context("creating temp grid staging tables")?;

    let mut mem_tsv = String::with_capacity(solved.memberships.len() * 24);
    for (osm_type, osm_id, grid_id) in &solved.memberships {
        mem_tsv.push(*osm_type);
        mem_tsv.push('\t');
        mem_tsv.push_str(&osm_id.to_string());
        mem_tsv.push('\t');
        mem_tsv.push_str(&copy_escape(grid_id));
        mem_tsv.push('\n');
    }

    let mut copy_mem = conn
        .copy_in_raw(
            "COPY power_grid_membership_stage (osm_type, osm_id, grid_id) FROM STDIN WITH (FORMAT text)",
        )
        .await
        .context("starting COPY into power_grid_membership_stage")?;
    copy_mem.send(mem_tsv.as_bytes()).await?;
    copy_mem.finish().await?;
    drop(mem_tsv);

    let mut stats_tsv = String::with_capacity(solved.stats.len() * 64);
    for s in &solved.stats {
        stats_tsv.push_str(&copy_escape(&s.grid_id));
        stats_tsv.push('\t');
        match &s.name {
            Some(name) => stats_tsv.push_str(&copy_escape(name)),
            None => stats_tsv.push_str("\\N"),
        }
        stats_tsv.push('\t');
        stats_tsv.push_str(&s.way_count.to_string());
        stats_tsv.push('\t');
        stats_tsv.push_str(&format!("{:.1}", s.approx_km));
        stats_tsv.push('\t');
        match s.max_voltage {
            Some(v) => stats_tsv.push_str(&v.to_string()),
            None => stats_tsv.push_str("\\N"),
        }
        stats_tsv.push('\n');
    }

    let mut copy_stats = conn
        .copy_in_raw(
            "COPY power_grid_stats_stage (grid_id, name, way_count, approx_km, max_voltage) FROM STDIN WITH (FORMAT text)",
        )
        .await
        .context("starting COPY into power_grid_stats_stage")?;
    copy_stats.send(stats_tsv.as_bytes()).await?;
    copy_stats.finish().await?;
    drop(stats_tsv);

    // Non-bridging secondary attachment:
    // (a) <40 kV / untagged AC lines terminating at an unambiguous labeled substation,
    // (b) plant polygons adjacent to an unambiguous labeled line endpoint,
    // (c) point substations/plants/generators adjacent to an unambiguous labeled line endpoint.
    sqlx::raw_sql("ANALYZE power_grid_membership_stage; ANALYZE power_grid_stats_stage;")
        .execute(&mut *conn)
        .await
        .context("analyzing grid staging tables")?;

    sqlx::query(
        "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id)
         SELECT 'W', l.osm_id, min(m.grid_id)
         FROM power_grid_membership_stage m
         JOIN power_polygon s
           ON s.osm_type = m.osm_type
          AND s.osm_id = m.osm_id
          AND s.kind = 'substation'
          AND NOT s.disused
          AND NOT s.construction
         JOIN power_line l
           ON l.kind IN ('line', 'cable')
          AND NOT l.is_dc
          AND NOT l.disused
          AND NOT l.construction
          AND NOT l.normally_open
          AND (l.max_voltage IS NULL OR l.max_voltage < $1)
          AND ST_DWithin(s.geom, l.geom, 15)
          AND (
              ST_DWithin(s.geom, ST_StartPoint(l.geom), 15)
              OR ST_DWithin(s.geom, ST_EndPoint(l.geom), 15)
          )
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_membership_stage ex
             WHERE ex.osm_type = 'W' AND ex.osm_id = l.osm_id
         )
         GROUP BY l.osm_id
         HAVING count(DISTINCT m.grid_id) = 1
         ON CONFLICT (osm_type, osm_id) DO NOTHING",
    )
    .bind(CORE_MIN_VOLTAGE)
    .execute(&mut *conn)
    .await
    .context("attaching secondary <40 kV lines to grids")?;

    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_labeled_line_endpoints;
         CREATE TEMP TABLE tmp_labeled_line_endpoints AS
         SELECT m.grid_id, ST_StartPoint(l.geom) AS pt
         FROM power_grid_membership_stage m
         JOIN power_line l
           ON m.osm_type = 'W' AND l.osm_id = m.osm_id
         WHERE l.kind IN ('line', 'cable')
           AND NOT l.is_dc AND NOT l.disused AND NOT l.construction AND NOT l.normally_open
         UNION ALL
         SELECT m.grid_id, ST_EndPoint(l.geom) AS pt
         FROM power_grid_membership_stage m
         JOIN power_line l
           ON m.osm_type = 'W' AND l.osm_id = m.osm_id
         WHERE l.kind IN ('line', 'cable')
           AND NOT l.is_dc AND NOT l.disused AND NOT l.construction AND NOT l.normally_open;
         ANALYZE tmp_labeled_line_endpoints;",
    )
    .execute(&mut *conn)
    .await
    .context("materializing labeled line endpoints for secondary attachment")?;

    sqlx::query(
        "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id)
         SELECT p.osm_type, p.osm_id, min(e.grid_id)
         FROM tmp_labeled_line_endpoints e
         JOIN power_polygon p
           ON p.kind = 'plant'
          AND NOT p.disused
          AND NOT p.construction
          AND ST_DWithin(p.geom, e.pt, 50)
         GROUP BY p.osm_type, p.osm_id
         HAVING count(DISTINCT e.grid_id) = 1
         ON CONFLICT (osm_type, osm_id) DO NOTHING",
    )
    .execute(&mut *conn)
    .await
    .context("attaching plant polygons to grids")?;

    sqlx::query(
        "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id)
         SELECT pt.osm_type, pt.osm_id, min(e.grid_id)
         FROM tmp_labeled_line_endpoints e
         JOIN power_point pt
           ON pt.kind IN ('substation', 'plant', 'generator')
          AND NOT pt.disused
          AND NOT pt.construction
          AND COALESCE(pt.substation, '') NOT IN ('converter', 'traction', 'transition')
          AND ST_DWithin(pt.geom, e.pt, 30)
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_membership_stage ex
             WHERE ex.osm_type = pt.osm_type AND ex.osm_id = pt.osm_id
         )
         GROUP BY pt.osm_type, pt.osm_id
         HAVING count(DISTINCT e.grid_id) = 1
         ON CONFLICT (osm_type, osm_id) DO NOTHING",
    )
    .execute(&mut *conn)
    .await
    .context("attaching point substations, plants, and generators to grids")?;

    let staged_members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM power_grid_membership_stage")
            .fetch_one(&mut *conn)
            .await?;

    // Diff-upsert inside a single transaction (zero ACCESS EXCLUSIVE lock, preserves table OID).
    sqlx::raw_sql(
        "BEGIN;
         DELETE FROM power_grid_membership m
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_membership_stage s
             WHERE s.osm_type = m.osm_type AND s.osm_id = m.osm_id
         );
         INSERT INTO power_grid_membership (osm_type, osm_id, grid_id)
         SELECT osm_type, osm_id, grid_id FROM power_grid_membership_stage
         ON CONFLICT (osm_type, osm_id) DO UPDATE
         SET grid_id = EXCLUDED.grid_id
         WHERE power_grid_membership.grid_id IS DISTINCT FROM EXCLUDED.grid_id;

         DELETE FROM power_grid_stats st
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_stats_stage s
             WHERE s.grid_id = st.grid_id
         );
         INSERT INTO power_grid_stats (grid_id, name, way_count, approx_km, max_voltage, updated_at)
         SELECT grid_id, name, way_count, approx_km, max_voltage, now()
         FROM power_grid_stats_stage
         ON CONFLICT (grid_id) DO UPDATE
         SET name        = EXCLUDED.name,
             way_count   = EXCLUDED.way_count,
             approx_km   = EXCLUDED.approx_km,
             max_voltage = EXCLUDED.max_voltage,
             updated_at  = now();
         COMMIT;",
    )
    .execute(&mut *conn)
    .await
    .context("swapping grid membership and stats")?;

    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_barrier_pts, tmp_conv_polys, tmp_dc_subs,
                              tmp_labeled_line_endpoints,
                              power_grid_membership_stage, power_grid_stats_stage;
         ANALYZE power_grid_membership;
         ANALYZE power_grid_stats;",
    )
    .execute(&mut *conn)
    .await
    .context("cleaning up temp tables and analyzing grid tables")?;

    let elapsed_ms = start.elapsed().as_millis() as u64;
    solved.memberships.clear();

    let top_summary: Vec<String> = solved
        .stats
        .iter()
        .take(10)
        .map(|s| format!("{}({}w/{:.0}km)", s.grid_id, s.way_count, s.approx_km))
        .collect();

    info!(
        bulk_lines = lines.len(),
        safe_subs = substations.len(),
        grids = solved.stats.len(),
        members = staged_members,
        collisions = solved.seed_collisions,
        freq_blocked_nodes = solved.freq_blocked_nodes,
        freq_blocked_subs = solved.freq_blocked_subs,
        fetch_ms,
        solve_ms,
        elapsed_ms,
        top = %top_summary.join(", "),
        "synchronous grid membership pass complete"
    );

    Ok(GridRunSummary {
        grids: solved.stats.len(),
        members: usize::try_from(staged_members).unwrap_or(0),
        collisions: solved.seed_collisions,
        elapsed_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_frequencies_and_mixed_pylons() {
        assert_eq!(classify_frequency(None), LineFreq::Unknown);
        assert_eq!(classify_frequency(Some("0")), LineFreq::Dc);
        assert_eq!(classify_frequency(Some("50")), LineFreq::Hz50);
        assert_eq!(classify_frequency(Some("60")), LineFreq::Hz60);
        assert_eq!(classify_frequency(Some("50;16.7")), LineFreq::Hz50);
        assert_eq!(classify_frequency(Some("16.7")), LineFreq::Traction);
        assert_eq!(classify_frequency(Some("25")), LineFreq::Traction);
        assert_eq!(classify_frequency(Some("50;60")), LineFreq::Mixed);
    }

    fn make_line(
        osm_id: i64,
        max_voltage: Option<i32>,
        freq: LineFreq,
        lat: f64,
        lon: f64,
        nodes: &[i64],
    ) -> BulkLine {
        BulkLine {
            osm_id,
            max_voltage,
            freq,
            length_km: 20.0,
            lat,
            lon,
            nodes: nodes.to_vec(),
        }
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
        let converter_nodes = HashSet::from([999]);
        let subs = vec![
            // Simple ERCOT substation (no busbar/bay) bridges way 1 (345kV) and way 2 (138kV)
            SubstationBridge {
                osm_type: 'W',
                osm_id: 5001,
                bridge_lines: true,
                way_ends: vec![(1, None), (2, None)],
            },
            // Detailed dual-grid switchyard (bridge_lines = false) must NOT merge way 2 & way 3
            SubstationBridge {
                osm_type: 'W',
                osm_id: 5003,
                bridge_lines: false,
                way_ends: vec![(2, None), (3, None)],
            },
            // Frequency-boundary substation touching 50Hz way 4 and 60Hz way 5 must NOT bridge
            SubstationBridge {
                osm_type: 'W',
                osm_id: 5002,
                bridge_lines: true,
                way_ends: vec![(4, None), (5, None)],
            },
        ];

        let out = solve_grids(&lines, &converter_nodes, &HashSet::new(), &subs, GRID_SEEDS);
        assert_eq!(out.seed_collisions, 0);
        assert_eq!(out.freq_blocked_subs, 1);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|(t, id, g)| ((*t, *id), g.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 1)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 2)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 5001)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 3)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 4)), Some(&"Japan-50Hz"));
        assert_eq!(by_key.get(&('W', 5)), Some(&"Japan-60Hz"));
        assert!(!by_key.contains_key(&('W', 5002)));
        assert!(!by_key.contains_key(&('W', 5003)));
    }

    #[test]
    fn detects_seed_collision_and_assigns_deterministic_unnamed_ids() {
        let lines = vec![
            make_line(10, Some(345_000), LineFreq::Hz60, 30.65, -97.70, &[1, 500]),
            make_line(11, Some(345_000), LineFreq::Hz60, 39.95, -82.99, &[500, 2]),
            make_line(900, Some(110_000), LineFreq::Hz50, -17.7, 177.9, &[70, 71]),
            make_line(850, Some(132_000), LineFreq::Hz50, -17.8, 178.0, &[71, 72]),
            make_line(840, Some(132_000), LineFreq::Hz50, -17.8, 178.1, &[72, 73]),
        ];
        let out = solve_grids(&lines, &HashSet::new(), &HashSet::new(), &[], GRID_SEEDS);
        assert_eq!(out.seed_collisions, 1);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|(t, id, g)| ((*t, *id), g.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 900)), Some(&"#840"));
        assert_eq!(by_key.get(&('W', 850)), Some(&"#840"));
        assert_eq!(by_key.get(&('W', 840)), Some(&"#840"));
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
        let out = solve_grids(
            &[stub, main_a, main_b],
            &HashSet::new(),
            &HashSet::new(),
            &[],
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|(t, id, g)| ((*t, *id), g.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 200)), Some(&"ONS-SIN"));
        assert_eq!(by_key.get(&('W', 201)), Some(&"ONS-SIN"));
        assert!(!by_key.contains_key(&('W', 100)));
    }

    #[test]
    fn interior_blocked_node_splits_single_way_and_isolates_coarse_endpoint_subs() {
        // Simulates both:
        // 1) Eagle Pass: a single busbar way (50) with an interior normally_open=yes
        //    switch node (900) between ERCOT (way 10) and CENACE-SIN (way 20).
        // 2) A mid-line open switch on a line (60) whose start touches coarse ERCOT
        //    substation W7001 and whose end touches coarse Eastern substation W7002.
        // 3) A closed ring bus (70) with only ONE open switch (902) stays connected
        //    through its unblocked loop node (300) and gets its grid_id once.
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
                60,
                Some(345_000),
                LineFreq::Hz60,
                35.00,
                -90.00,
                &[150, 901, 250],
            ),
            make_line(
                30,
                Some(345_000),
                LineFreq::Hz60,
                39.95,
                -82.99,
                &[260, 261],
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
        let blocked = HashSet::from([900, 901, 902]);
        let subs = vec![
            SubstationBridge {
                osm_type: 'W',
                osm_id: 7001,
                bridge_lines: true,
                way_ends: vec![(10, Some(true)), (60, Some(true))],
            },
            SubstationBridge {
                osm_type: 'W',
                osm_id: 7002,
                bridge_lines: true,
                way_ends: vec![(60, Some(false)), (30, Some(true))],
            },
        ];

        let out = solve_grids(&lines, &blocked, &HashSet::new(), &subs, GRID_SEEDS);
        assert_eq!(out.seed_collisions, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|(t, id, g)| ((*t, *id), g.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 20)), Some(&"CENACE-SIN"));
        assert_eq!(by_key.get(&('W', 30)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 7001)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 7002)), Some(&"Eastern"));
        // Cross-grid split ways (50, 60) must not be assigned a single grid_id
        assert!(!by_key.contains_key(&('W', 50)));
        assert!(!by_key.contains_key(&('W', 60)));
        // Single-grid ring bus (70) stays in ERCOT and is emitted exactly once
        assert_eq!(by_key.get(&('W', 70)), Some(&"ERCOT"));
        assert_eq!(
            out.memberships
                .iter()
                .filter(|(t, id, _)| *t == 'W' && *id == 70)
                .count(),
            1
        );
    }

    #[test]
    fn split_unnamed_way_never_emits_duplicate_grid_stat_ids() {
        // A single 20 km unnamed way (999) split across an interior blocked node (555)
        // creates two >= 5 km unnamed components that both have way 999 as their sole way.
        // Verify stats has two distinct grid_ids (no duplicate primary key in power_grid_stats).
        let lines = vec![make_line(
            999,
            Some(138_000),
            LineFreq::Hz50,
            -17.7,
            177.9,
            &[1, 2, 555, 3, 4],
        )];
        let blocked = HashSet::from([555]);

        let out = solve_grids(&lines, &blocked, &HashSet::new(), &[], GRID_SEEDS);
        assert_eq!(out.stats.len(), 2);
        let unique_ids: HashSet<&str> = out.stats.iter().map(|s| s.grid_id.as_str()).collect();
        assert_eq!(
            unique_ids.len(),
            2,
            "duplicate grid_ids in stats: {:?}",
            out.stats
        );
        assert!(unique_ids.contains("#999"));
        assert!(unique_ids.contains("#999-2"));
    }

    #[test]
    fn crossing_node_keeps_each_way_continuous_without_merging_crossing_ways() {
        // Two separate lines (ERCOT way 10 -> way 11, and Eastern way 20 -> way 21)
        // share a line_management=cross tower (node 777) as an interior vertex.
        // Neither way should split across node 777, nor should ERCOT merge with Eastern.
        let lines = vec![
            make_line(
                10,
                Some(69_000),
                LineFreq::Hz60,
                30.65,
                -97.70,
                &[100, 777, 101],
            ),
            make_line(11, Some(69_000), LineFreq::Hz60, 30.70, -97.60, &[101, 102]),
            make_line(
                20,
                Some(115_000),
                LineFreq::Hz60,
                39.95,
                -82.99,
                &[200, 777, 201],
            ),
            make_line(
                21,
                Some(115_000),
                LineFreq::Hz60,
                40.00,
                -82.90,
                &[201, 202],
            ),
        ];
        let crossing = HashSet::from([777]);

        let out = solve_grids(&lines, &HashSet::new(), &crossing, &[], GRID_SEEDS);
        assert_eq!(out.seed_collisions, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|(t, id, g)| ((*t, *id), g.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 11)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 20)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 21)), Some(&"Eastern"));
    }
}
