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
pub(crate) const CORE_MIN_VOLTAGE: i32 = 40_000;

/// Session-level Postgres advisory lock key ("PMGRIDSL" in ASCII) ensuring
/// worker scheduled/accelerated runs and manual `compute-grids` CLI runs
/// never execute concurrently.
pub const GRID_SOLVE_ADVISORY_LOCK_KEY: i64 = 0x504D_4752_4944_534C;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitKind {
    Circuit,
    Route,
}

#[derive(Debug, Clone)]
pub struct CircuitRelation {
    pub osm_id: i64,
    pub kind: CircuitKind,
    pub normally_open: bool,
    pub max_voltage: Option<i32>,
    pub freq: LineFreq,
    pub way_ids: Vec<i64>,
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
    Circuit(i64),
}

impl std::fmt::Display for EdgeReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Node(nid) => write!(f, "node/{nid}"),
            Self::Substation(t, id) => write!(f, "sub/{t}{id}"),
            Self::Circuit(cid) => write!(f, "circuit/{cid}"),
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridMembership {
    pub osm_type: char,
    pub osm_id: i64,
    pub grid_id: String,
    /// Sorted list of all synchronous grids when a feature spans >= 2 grids
    /// (multi-circuit shared-pylon ways, dual-grid substations/plants); `None`
    /// for single-grid features.
    pub grid_ids: Option<Vec<String>>,
}

/// One contiguous vertex slice `[v_start..=v_end]` (1-based inclusive, matching
/// PostGIS `ST_PointN`) of an unsplit OSM way partitioned across one or more
/// interior electrical barriers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSplitPart {
    pub osm_id: i64,
    pub part_idx: i64,
    pub v_start: i32,
    pub v_end: i32,
    pub expected_npoints: i32,
    pub grid_id: Option<String>,
    pub grid_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct SolveOutput {
    pub memberships: Vec<GridMembership>,
    pub line_splits: Vec<LineSplitPart>,
    pub stats: Vec<GridStatRow>,
    pub seed_collisions: usize,
    pub freq_blocked_nodes: usize,
    pub freq_blocked_subs: usize,
    pub multi_circuit_ways: usize,
    pub open_circuit_ways: usize,
    pub circuit_partitioned_nodes: usize,
}

fn has_freq_conflict(seg_indices: &[usize], seg_freq: &[LineFreq]) -> bool {
    let mut seen_50 = false;
    let mut seen_60 = false;
    for &seg_idx in seg_indices {
        match seg_freq[seg_idx] {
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
    pub seg_freq: Vec<LineFreq>,
    pub seg_max_voltage: Vec<Option<i32>>,
    pub line_seg_range: Vec<(usize, usize)>,
    pub line_runs: Vec<(usize, usize)>,
    pub line_run_range: Vec<(usize, usize)>,
    pub way_to_idx: HashMap<i64, usize>,
    pub node_bridges: Vec<(i64, Vec<usize>)>,
    pub circuit_bridges: Vec<(i64, Vec<usize>)>,
    pub sub_bridges: Vec<(char, i64, bool, Vec<usize>)>,
    pub comps: HashMap<usize, CompAcc>,
    pub root_seeds: HashMap<usize, Vec<(&'a GridSeed, usize)>>,
    pub freq_blocked_nodes: usize,
    pub freq_blocked_subs: usize,
    pub multi_circuit_ways: usize,
    pub open_circuit_ways: usize,
    pub circuit_partitioned_nodes: usize,
}

#[derive(Debug, Clone, Copy)]
struct WayCircuitRef {
    osm_id: i64,
    normally_open: bool,
    max_voltage: Option<i32>,
    freq: LineFreq,
}

pub(crate) fn build_topology<'a>(
    lines: &[BulkLine],
    blocked_nodes: &HashSet<i64>,
    crossing_nodes: &HashSet<i64>,
    substations: &[SubstationBridge],
    circuits: &[CircuitRelation],
    seeds: &'a [GridSeed],
) -> GridTopology<'a> {
    let n = lines.len();
    let mut way_to_idx: HashMap<i64, usize> = HashMap::with_capacity(n);
    for (idx, l) in lines.iter().enumerate() {
        way_to_idx.insert(l.osm_id, idx);
    }

    // Index bulk AC circuit relations by BulkLine index. Non-AC (DC, traction,
    // mixed) and sub-40 kV distribution circuits are ignored so mapping only a
    // traction or distribution underbuild never drops an active transmission line.
    let mut line_circuits: Vec<Vec<WayCircuitRef>> = vec![Vec::new(); n];
    for c in circuits {
        if c.way_ids.is_empty()
            || matches!(c.freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed)
            || c.max_voltage.is_some_and(|v| v < CORE_MIN_VOLTAGE)
        {
            continue;
        }
        let cref = WayCircuitRef {
            osm_id: c.osm_id,
            normally_open: c.normally_open,
            max_voltage: c.max_voltage,
            freq: c.freq,
        };
        for &wid in &c.way_ids {
            if let Some(&line_idx) = way_to_idx.get(&wid) {
                line_circuits[line_idx].push(cref);
            }
        }
    }

    // Expand each BulkLine into electrical segments:
    //  - 0 segments if all bulk AC circuits on the way are normally_open (or all
    //    way nodes are blocked),
    //  - 1 segment per unblocked node run for un-circuited or single-circuit ways,
    //  - k segments per unblocked node run for multi-circuit ways carrying k >= 2
    //    active circuits (allowing shared-pylon corridors to stay isolated across
    //    synchronous grid boundaries while keeping each circuit continuous).
    let mut seg_to_line: Vec<usize> = Vec::with_capacity(n);
    let mut seg_circuit: Vec<Option<i64>> = Vec::with_capacity(n);
    let mut seg_is_multi: Vec<bool> = Vec::with_capacity(n);
    let mut seg_freq: Vec<LineFreq> = Vec::with_capacity(n);
    let mut seg_max_voltage: Vec<Option<i32>> = Vec::with_capacity(n);
    let mut seg_is_start: Vec<bool> = Vec::with_capacity(n);
    let mut seg_is_end: Vec<bool> = Vec::with_capacity(n);
    let mut line_seg_range: Vec<(usize, usize)> = vec![(0, 0); n];
    let mut line_runs: Vec<(usize, usize)> = Vec::with_capacity(n);
    let mut line_run_range: Vec<(usize, usize)> = vec![(0, 0); n];
    let mut node_to_segs: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut crossing_circuit_segs: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    let mut circuit_segs: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut circuit_has_blocked: HashSet<i64> = HashSet::new();
    let mut multi_interior_nodes: HashSet<i64> = HashSet::new();
    let mut multi_circuit_ways = 0usize;
    let mut open_circuit_ways = 0usize;

    for (idx, l) in lines.iter().enumerate() {
        let seg_start = seg_to_line.len();
        let crefs = &mut line_circuits[idx];
        if crefs.len() > 1 {
            crefs.sort_unstable_by_key(|c| c.osm_id);
            crefs.dedup_by_key(|c| c.osm_id);
        }

        let has_open_circuit = crefs.iter().any(|c| c.normally_open);
        let active_circuits: Vec<WayCircuitRef> =
            crefs.iter().copied().filter(|c| !c.normally_open).collect();

        if active_circuits.is_empty() && has_open_circuit {
            open_circuit_ways += 1;
            line_seg_range[idx] = (seg_start, seg_start);
            continue;
        }

        let is_multi = active_circuits.len() >= 2;
        if is_multi {
            multi_circuit_ways += 1;
        }

        // Compute unblocked node runs along the way (empty nodes list is kept as a
        // single synthetic run for substation-only unit tests).
        let mut runs: Vec<(usize, usize, bool, bool)> = Vec::new();
        let mut way_has_blocked = false;
        if l.nodes.is_empty() {
            runs.push((0, 0, true, true));
        } else {
            let mut run_start: Option<usize> = None;
            for (pos, &nid) in l.nodes.iter().enumerate() {
                if blocked_nodes.contains(&nid) {
                    way_has_blocked = true;
                    if let Some(start) = run_start.take() {
                        runs.push((start, pos, start == 0, false));
                    }
                } else if run_start.is_none() {
                    run_start = Some(pos);
                }
            }
            if let Some(start) = run_start {
                runs.push((start, l.nodes.len(), start == 0, true));
            }
        }

        if way_has_blocked {
            for c in &active_circuits {
                circuit_has_blocked.insert(c.osm_id);
            }
        }

        if runs.is_empty() {
            line_seg_range[idx] = (seg_start, seg_start);
            continue;
        }

        let run_range_start = line_runs.len();
        for &(start, end, _, _) in &runs {
            line_runs.push((start, end));
        }
        line_run_range[idx] = (run_range_start, line_runs.len());

        let conductors: Vec<(Option<i64>, LineFreq, Option<i32>)> = if active_circuits.is_empty() {
            vec![(None, l.freq, l.max_voltage)]
        } else {
            active_circuits
                .iter()
                .map(|c| {
                    let eff_freq = if c.freq != LineFreq::Unknown {
                        c.freq
                    } else {
                        l.freq
                    };
                    (Some(c.osm_id), eff_freq, c.max_voltage.or(l.max_voltage))
                })
                .collect()
        };

        for (cid, eff_freq, eff_voltage) in conductors {
            for &(start, end, is_start, is_end) in &runs {
                let seg_idx = seg_to_line.len();
                seg_to_line.push(idx);
                seg_circuit.push(cid);
                seg_is_multi.push(is_multi);
                seg_freq.push(eff_freq);
                seg_max_voltage.push(eff_voltage);
                seg_is_start.push(is_start);
                seg_is_end.push(is_end);
                if let Some(circuit_id) = cid {
                    circuit_segs.entry(circuit_id).or_default().push(seg_idx);
                }
                for (offset, &nid) in l.nodes[start..end].iter().enumerate() {
                    if crossing_nodes.contains(&nid) {
                        if let Some(circuit_id) = cid {
                            crossing_circuit_segs
                                .entry((nid, circuit_id))
                                .or_default()
                                .push(seg_idx);
                        }
                        continue;
                    }
                    node_to_segs.entry(nid).or_default().push(seg_idx);
                    if is_multi {
                        let pos = start + offset;
                        if pos > 0 && pos + 1 < l.nodes.len() {
                            multi_interior_nodes.insert(nid);
                        }
                    }
                }
            }
        }

        line_seg_range[idx] = (seg_start, seg_to_line.len());
    }

    let mut dsu = Dsu::new(seg_to_line.len());
    let mut freq_blocked_nodes = 0usize;
    let mut freq_blocked_subs = 0usize;
    let mut circuit_partitioned_nodes = 0usize;

    // Track applied bridges for on-demand BFS and min-cut diagnostics.
    // At nodes touching a multi-circuit way, partition incident segments by
    // circuit_id whenever at least one named circuit routes across the node onto
    // another way; otherwise fall back to standard node bridging so single-circuit
    // T-taps, point substations, and un-circuited substation portals stay connected.
    let mut node_bridges: Vec<(i64, Vec<usize>)> = Vec::new();
    for (nid, mut incident) in node_to_segs {
        if incident.len() < 2 {
            continue;
        }
        incident.sort_unstable();
        incident.dedup();
        if incident.len() < 2 {
            continue;
        }

        let has_multi_circuit = incident.iter().any(|&s| seg_is_multi[s]);
        if has_multi_circuit {
            let has_multiple_ways = incident[1..]
                .iter()
                .any(|&s| seg_to_line[s] != seg_to_line[incident[0]]);
            let mut buckets: Vec<(Option<i64>, Vec<usize>)> = Vec::new();
            for &s in &incident {
                let cid = seg_circuit[s];
                if let Some((_, list)) = buckets.iter_mut().find(|(k, _)| *k == cid) {
                    list.push(s);
                } else {
                    buckets.push((cid, vec![s]));
                }
            }
            let circuit_routes_here = has_multiple_ways
                && buckets.iter().any(|(cid, segs)| {
                    cid.is_some()
                        && segs.len() >= 2
                        && segs[1..]
                            .iter()
                            .any(|&s| seg_to_line[s] != seg_to_line[segs[0]])
                });
            let multi_passes_through = multi_interior_nodes.contains(&nid);
            // Never fall back to unioning distinct circuits of a multi-circuit way
            // at its own interior pylon, dead-end, or interior tap nodes; only fall
            // back at multi-circuit endpoints where another way meets it and no named
            // circuit routes across the node (e.g. an un-circuited substation portal).
            if !has_multiple_ways || circuit_routes_here || multi_passes_through {
                if circuit_routes_here || (has_multiple_ways && multi_passes_through) {
                    circuit_partitioned_nodes += 1;
                }
                buckets.sort_unstable_by_key(|(cid, _)| *cid);
                for (_, mut bucket) in buckets {
                    if bucket.len() < 2 {
                        continue;
                    }
                    bucket.sort_unstable();
                    if has_freq_conflict(&bucket, &seg_freq) {
                        freq_blocked_nodes += 1;
                        continue;
                    }
                    let first = bucket[0];
                    for &other in &bucket[1..] {
                        dsu.union(first, other);
                    }
                    node_bridges.push((nid, bucket));
                }
                continue;
            }
        }

        if has_freq_conflict(&incident, &seg_freq) {
            freq_blocked_nodes += 1;
            continue;
        }
        let first = incident[0];
        for &other in &incident[1..] {
            dsu.union(first, other);
        }
        node_bridges.push((nid, incident));
    }

    // At `line_management=cross` towers, perpendicular lines stay isolated,
    // but consecutive ways belonging to the same active `power=circuit` /
    // `route=power` relation (e.g. a circuit split at a crossing tower) remain
    // electrically continuous across the tower.
    for ((nid, _cid), mut bucket) in crossing_circuit_segs {
        if bucket.len() < 2 {
            continue;
        }
        bucket.sort_unstable();
        bucket.dedup();
        if bucket.len() < 2 {
            continue;
        }
        if has_freq_conflict(&bucket, &seg_freq) {
            freq_blocked_nodes += 1;
            continue;
        }
        let first = bucket[0];
        for &other in &bucket[1..] {
            dsu.union(first, other);
        }
        node_bridges.push((nid, bucket));
    }

    // Trust active bulk AC circuit relations for connectivity across non-barrier
    // gaps (`substation=transition`, unsnapped endpoints, unmapped underground
    // cable spans, detailed switchyard portals) whenever none of the circuit's
    // member ways contain a hard `blocked_node` (`normally_open=yes` switch,
    // `jumper=no`, or converter). Circuits with a blocked node fall back to
    // node-by-node + crossing-node connectivity so the barrier still splits them.
    let mut circuit_bridges: Vec<(i64, Vec<usize>)> = Vec::new();
    for (cid, mut segs) in circuit_segs {
        if circuit_has_blocked.contains(&cid) || segs.len() < 2 {
            continue;
        }
        segs.sort_unstable();
        segs.dedup();
        if segs.len() < 2 {
            continue;
        }
        if has_freq_conflict(&segs, &seg_freq) {
            freq_blocked_nodes += 1;
            continue;
        }
        let mut local_dsu = Dsu::new(segs.len());
        let mut local_node_first: HashMap<i64, usize> = HashMap::new();
        for (local_idx, &seg_idx) in segs.iter().enumerate() {
            let line_idx = seg_to_line[seg_idx];
            for &nid in &lines[line_idx].nodes {
                if let Some(&prev) = local_node_first.get(&nid) {
                    local_dsu.union(prev, local_idx);
                } else {
                    local_node_first.insert(nid, local_idx);
                }
            }
        }
        let first_local_root = local_dsu.find(0);
        let has_gap = (1..segs.len()).any(|i| local_dsu.find(i) != first_local_root);
        if !has_gap {
            continue;
        }
        let first = segs[0];
        for &other in &segs[1..] {
            dsu.union(first, other);
        }
        circuit_bridges.push((cid, segs));
    }

    let mut sub_bridges: Vec<(char, i64, bool, Vec<usize>)> = Vec::with_capacity(substations.len());
    for sub in substations {
        let mut incident: Vec<usize> = Vec::with_capacity(sub.way_ends.len());
        for &(wid, is_start) in &sub.way_ends {
            let Some(&line_idx) = way_to_idx.get(&wid) else {
                continue;
            };
            let (seg_start, seg_end) = line_seg_range[line_idx];
            match is_start {
                Some(true) => {
                    for (off, &flag) in seg_is_start[seg_start..seg_end].iter().enumerate() {
                        if flag {
                            incident.push(seg_start + off);
                        }
                    }
                }
                Some(false) => {
                    for (off, &flag) in seg_is_end[seg_start..seg_end].iter().enumerate() {
                        if flag {
                            incident.push(seg_start + off);
                        }
                    }
                }
                None => {
                    incident.extend(seg_start..seg_end);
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
            if has_freq_conflict(&incident, &seg_freq) {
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
    let mut counted_roots: Vec<usize> = Vec::new();
    for (line_idx, l) in lines.iter().enumerate() {
        let (seg_start, seg_end) = line_seg_range[line_idx];
        let seg_count = seg_end - seg_start;
        if seg_count == 0 {
            continue;
        }
        let is_split = seg_count > 1;
        let km_per_seg = l.length_km / seg_count as f64;
        counted_roots.clear();
        for (off, &seg_v) in seg_max_voltage[seg_start..seg_end].iter().enumerate() {
            let root = dsu.find(seg_start + off);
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
            acc.approx_km += km_per_seg;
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

    // Match curated seeds to the largest compatible component within radius_km,
    // picking the highest-voltage (tie-broken by closest) line in that component
    // as the BFS diagnostic anchor.
    let mut seed_anchors: Vec<(&GridSeed, usize)> = Vec::new();
    for seed in seeds {
        let mut best: Option<(usize, f64, i32, f64)> = None;
        for (seg_idx, &line_idx) in seg_to_line.iter().enumerate() {
            if seg_freq[seg_idx].conflicts_with(seed.freq) {
                continue;
            }
            let l = &lines[line_idx];
            let dist = haversine_km(seed.lat, seed.lon, l.lat, l.lon);
            if dist > seed.radius_km {
                continue;
            }
            let root = dsu.find(seg_idx);
            let comp_km = comps.get(&root).map_or(0.0, |c| c.approx_km);
            let v = seg_max_voltage[seg_idx].unwrap_or(0);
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
        seg_freq,
        seg_max_voltage,
        line_seg_range,
        line_runs,
        line_run_range,
        way_to_idx,
        node_bridges,
        circuit_bridges,
        sub_bridges,
        comps,
        root_seeds,
        freq_blocked_nodes,
        freq_blocked_subs,
        multi_circuit_ways,
        open_circuit_ways,
        circuit_partitioned_nodes,
    }
}

fn resolve_grid_set(
    seg_indices: impl IntoIterator<Item = usize>,
    dsu: &mut Dsu,
    root_label: &HashMap<usize, (String, Option<String>)>,
) -> Vec<String> {
    let mut grids: Vec<String> = Vec::new();
    for s in seg_indices {
        let root = dsu.find(s);
        if let Some((gid, _)) = root_label.get(&root)
            && !grids.contains(gid)
        {
            grids.push(gid.clone());
        }
    }
    grids.sort();
    grids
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

/// Partition an unsplit OSM way's vertex range `0..node_count` into gap-free,
/// contiguous 1-based inclusive `[v_start..=v_end]` slices matching its
/// unblocked node runs and their resolved synchronous grids.
///
/// Each run `[s, e)` extends inclusively by at most one vertex on each side to
/// meet adjacent blocked boundary nodes; multi-node blocked gaps and leading /
/// trailing multi-blocked prefixes are emitted as unlabeled (`grid_id = None`)
/// parts so no way geometry is ever dropped. Adjacent slices with identical
/// grid sets are coalesced.
fn partition_split_way(
    osm_id: i64,
    node_count: usize,
    runs: &[(usize, usize)],
    run_grids: &[Vec<String>],
) -> Vec<LineSplitPart> {
    debug_assert_eq!(runs.len(), run_grids.len());
    if node_count < 2 || runs.is_empty() {
        return Vec::new();
    }
    let Ok(expected_npoints) = i32::try_from(node_count) else {
        return Vec::new();
    };

    let last_idx = node_count - 1;
    let mut raw: Vec<(usize, usize, Vec<String>)> = Vec::with_capacity(runs.len() + 2);
    let mut cursor = 0usize;

    for (&(s, e), grids) in runs.iter().zip(run_grids.iter()) {
        let left = s.saturating_sub(1);
        let right = e.min(last_idx);
        if left > cursor {
            raw.push((cursor, left, Vec::new()));
        }
        if left < right {
            raw.push((left, right, grids.clone()));
            cursor = right;
        }
    }
    if cursor < last_idx {
        raw.push((cursor, last_idx, Vec::new()));
    }

    let mut merged: Vec<(usize, usize, Vec<String>)> = Vec::with_capacity(raw.len());
    for (a, b, grids) in raw {
        if let Some(prev) = merged.last_mut()
            && prev.1 == a
            && prev.2 == grids
        {
            prev.1 = b;
            continue;
        }
        merged.push((a, b, grids));
    }

    merged
        .into_iter()
        .enumerate()
        .map(|(part_idx, (a, b, grids))| {
            let (grid_id, grid_ids) = split_grid_fields(grids);
            LineSplitPart {
                osm_id,
                part_idx: part_idx as i64,
                v_start: (a + 1) as i32,
                v_end: (b + 1) as i32,
                expected_npoints,
                grid_id,
                grid_ids,
            }
        })
        .collect()
}

/// Core pure-Rust synchronous grid solver (easily unit-testable without Postgres).
pub fn solve_grids(
    lines: &[BulkLine],
    blocked_nodes: &HashSet<i64>,
    crossing_nodes: &HashSet<i64>,
    substations: &[SubstationBridge],
    circuits: &[CircuitRelation],
    seeds: &[GridSeed],
) -> SolveOutput {
    let n = lines.len();
    let GridTopology {
        mut dsu,
        seg_to_line,
        seg_freq: _,
        seg_max_voltage: _,
        line_seg_range,
        line_runs,
        line_run_range,
        way_to_idx,
        node_bridges,
        circuit_bridges,
        sub_bridges,
        comps,
        root_seeds,
        freq_blocked_nodes,
        freq_blocked_subs,
        multi_circuit_ways,
        open_circuit_ways,
        circuit_partitioned_nodes,
    } = build_topology(
        lines,
        blocked_nodes,
        crossing_nodes,
        substations,
        circuits,
        seeds,
    );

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
        for (cid, incident) in &circuit_bridges {
            if incident.len() < 2 || !colliding_roots.contains(&dsu.find(incident[0])) {
                continue;
            }
            let hub = incident[0];
            for &other in &incident[1..] {
                adj.entry(hub)
                    .or_default()
                    .push((other, EdgeReason::Circuit(*cid)));
                adj.entry(other)
                    .or_default()
                    .push((hub, EdgeReason::Circuit(*cid)));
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

    // Emit bulk way memberships, split-way slices, and substation memberships:
    //  - Single-run ways (including multi-circuit shared-pylon corridors) emit a
    //    single membership row with `grid_ids` populated when spanning >= 2 grids.
    //  - Multi-run ways divided by an interior barrier emit gap-free vertex slices
    //    in `line_splits` whenever their runs resolve to differing grid sets (or a
    //    single whole-way membership when all runs share the same grid set, e.g.
    //    a closed ring bus with one open switch).
    //  - Substations emit a single membership row covering all distinct grids of
    //    their incident bulk lines (`grid_ids` populated for dual-grid yards).
    let mut memberships: Vec<GridMembership> = Vec::with_capacity(n + sub_bridges.len());
    let mut line_splits: Vec<LineSplitPart> = Vec::new();
    for (idx, l) in lines.iter().enumerate() {
        let (seg_start, seg_end) = line_seg_range[idx];
        if seg_start == seg_end {
            continue;
        }
        let (run_start, run_end) = line_run_range[idx];
        let num_runs = run_end - run_start;
        if num_runs <= 1 {
            let grids = resolve_grid_set(seg_start..seg_end, &mut dsu, &root_label);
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

        let num_conductors = (seg_end - seg_start) / num_runs;
        let run_grids: Vec<Vec<String>> = (0..num_runs)
            .map(|r| {
                resolve_grid_set(
                    (0..num_conductors).map(|c| seg_start + c * num_runs + r),
                    &mut dsu,
                    &root_label,
                )
            })
            .collect();

        if run_grids.iter().all(|g| g == &run_grids[0]) {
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

        line_splits.extend(partition_split_way(
            l.osm_id,
            l.nodes.len(),
            &line_runs[run_start..run_end],
            &run_grids,
        ));
    }

    let mut seen_subs: HashSet<(char, i64)> = HashSet::with_capacity(sub_bridges.len());
    for (stype, sid, _, incident) in &sub_bridges {
        if incident.is_empty()
            || !seen_subs.insert((*stype, *sid))
            || (*stype == 'W' && way_to_idx.contains_key(sid))
        {
            continue;
        }
        let grids = resolve_grid_set(incident.iter().copied(), &mut dsu, &root_label);
        if let (Some(grid_id), grid_ids) = split_grid_fields(grids) {
            memberships.push(GridMembership {
                osm_type: *stype,
                osm_id: *sid,
                grid_id,
                grid_ids,
            });
        }
    }

    SolveOutput {
        memberships,
        line_splits,
        stats,
        seed_collisions,
        freq_blocked_nodes,
        freq_blocked_subs,
        multi_circuit_ways,
        open_circuit_ways,
        circuit_partitioned_nodes,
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
///
/// Using set intersection tolerates local unbridged radial AC stubs terminating
/// inside an opaque converter substation alongside the main synchronous grid,
/// while still rejecting inter-grid ties (empty intersection), offshore/one-ended
/// links (empty intersection), and dual-grid back-to-back converters (>=2 shared grids).
///
/// Runs as a post-solve pass after synchronous AC grids are finalized so HVDC
/// corridors can never bridge distinct AC grids during the primary solve.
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
        // Intersect AC grids across all terminals: local unbridged radial stubs
        // inside a converter yard cancel out across opposite ends, leaving a
        // unique shared synchronous grid iff every terminal connects to it.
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

fn copy_escape_text_array(items: &[String]) -> String {
    let mut array_lit = String::from("{");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            array_lit.push(',');
        }
        array_lit.push('"');
        for c in item.chars() {
            match c {
                '\\' => array_lit.push_str("\\\\"),
                '"' => array_lit.push_str("\\\""),
                _ => array_lit.push(c),
            }
        }
        array_lit.push('"');
    }
    array_lit.push('}');
    copy_escape(&array_lit)
}

pub(crate) struct GridGraph {
    pub has_slim_ways: bool,
    pub lines: Vec<BulkLine>,
    pub blocked_nodes: HashSet<i64>,
    pub dc_blocked_nodes: HashSet<i64>,
    pub crossing_nodes: HashSet<i64>,
    pub substations: Vec<SubstationBridge>,
    pub circuits: Vec<CircuitRelation>,
}

pub(crate) async fn fetch_grid_graph(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<GridGraph> {
    let has_slim_ways: bool =
        sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking planet_osm_ways")?;

    // 1. Materialize converter points, normally-open switches and jumper=no
    //    dead-end breaks, line_management=cross towers, opaque converter
    //    substation yards, and HVDC-adjacent substations once in a single scan
    //    of power_point using tiny point/endpoint-driven spatial probes.
    //
    //    Detailed converter substations that already have an explicit
    //    power=converter node or closed-way building wired to their internal
    //    lines are excluded from tmp_conv_polys so their separate AC busbar
    //    yards stay intact while the wired converter nodes/buildings act as
    //    the electrical barriers.
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_barrier_pts, tmp_conv_barrier_nodes,
                              tmp_conv_polys, tmp_dc_subs, tmp_circuit_voltage,
                              power_grid_membership_stage, power_grid_stats_stage;

         CREATE TEMP TABLE tmp_barrier_pts AS
         SELECT
             osm_type,
             osm_id,
             kind,
             (
                 kind = 'converter'
                 OR (
                     osm_type = 'N'
                     AND normally_open
                     AND kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
                 )
             ) AS is_barrier,
             (
                 osm_type = 'N'
                 AND line_management IS NOT NULL
                 AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
             ) AS is_crossing,
             geom
         FROM power_point
         WHERE kind = 'converter'
            OR (
                osm_type = 'N'
                AND normally_open
                AND kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                osm_type = 'N'
                AND line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
            );
         CREATE INDEX ON tmp_barrier_pts USING gist (geom);
         ANALYZE tmp_barrier_pts;",
    )
    .execute(&mut **conn)
    .await
    .context("materializing barrier point temp table")?;

    if has_slim_ways {
        sqlx::raw_sql(
            "CREATE TEMP TABLE tmp_conv_barrier_nodes AS
             SELECT c.osm_id AS nid, c.geom
             FROM tmp_barrier_pts c
             WHERE c.kind = 'converter' AND c.osm_type = 'N'
             UNION
             SELECT unnest(w.nodes) AS nid, c.geom
             FROM tmp_barrier_pts c
             JOIN planet_osm_ways w ON w.id = c.osm_id
             WHERE c.kind = 'converter' AND c.osm_type = 'W';
             CREATE INDEX ON tmp_conv_barrier_nodes USING gist (geom);
             ANALYZE tmp_conv_barrier_nodes;

             CREATE TEMP TABLE tmp_conv_polys AS
             WITH raw_conv_polys AS (
                 SELECT poly.osm_type, poly.osm_id, poly.geom
                 FROM power_polygon poly
                 WHERE poly.kind = 'substation'
                   AND power_substation_has_any(poly.substation, ARRAY['converter'])
                 UNION
                 SELECT poly.osm_type, poly.osm_id, poly.geom
                 FROM tmp_barrier_pts c
                 JOIN power_polygon poly
                   ON poly.kind = 'substation'
                  AND ST_DWithin(poly.geom, c.geom, 30)
                 WHERE c.kind = 'converter'
             )
             SELECT cp.osm_type, cp.osm_id, cp.geom
             FROM raw_conv_polys cp
             WHERE NOT EXISTS (
                 SELECT 1
                 FROM tmp_conv_barrier_nodes cn
                 JOIN power_line l
                   ON ST_Intersects(cp.geom, l.geom)
                  AND NOT l.disused
                  AND NOT l.construction
                 JOIN planet_osm_ways w ON w.id = l.osm_id
                 WHERE ST_Intersects(cp.geom, cn.geom)
                   AND cn.nid = ANY(w.nodes)
             );
             CREATE INDEX ON tmp_conv_polys USING gist (geom);
             CREATE INDEX ON tmp_conv_polys (osm_type, osm_id);
             ANALYZE tmp_conv_polys;",
        )
        .execute(&mut **conn)
        .await
        .context("materializing opaque converter polygon temp tables")?;
    } else {
        sqlx::raw_sql(
            "CREATE TEMP TABLE tmp_conv_polys AS
             SELECT poly.osm_type, poly.osm_id, poly.geom
             FROM power_polygon poly
             WHERE poly.kind = 'substation'
               AND power_substation_has_any(poly.substation, ARRAY['converter'])
             UNION
             SELECT poly.osm_type, poly.osm_id, poly.geom
             FROM tmp_barrier_pts c
             JOIN power_polygon poly
               ON poly.kind = 'substation'
              AND ST_DWithin(poly.geom, c.geom, 30)
             WHERE c.kind = 'converter';
             CREATE INDEX ON tmp_conv_polys USING gist (geom);
             CREATE INDEX ON tmp_conv_polys (osm_type, osm_id);
             ANALYZE tmp_conv_polys;",
        )
        .execute(&mut **conn)
        .await
        .context("materializing converter polygon temp table")?;
    }

    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_dc_subs AS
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
    .context("materializing HVDC substation temp table")?;

    // Collect explicit barrier nodes (converter nodes/building perimeters and
    // normally-open switch / jumper=no nodes) plus, for the primary AC solve,
    // ANY node (tagged power_point OR untagged AC way vertex) inside opaque
    // converter substation yards. Keeping `dc_blocked_nodes` restricted to
    // explicit barriers lets post-solve HVDC corridors stay continuous through
    // DC filter/portal yards (`substation=converter`) on their way to the
    // converter station.
    let dc_blocked_node_rows: Vec<i64> = if has_slim_ways {
        sqlx::query_scalar(
            "SELECT osm_id FROM tmp_barrier_pts WHERE osm_type = 'N' AND is_barrier
             UNION
             SELECT nid FROM tmp_conv_barrier_nodes",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching explicit HVDC barrier node IDs")?
    } else {
        sqlx::query_scalar("SELECT osm_id FROM tmp_barrier_pts WHERE osm_type = 'N' AND is_barrier")
            .fetch_all(&mut **conn)
            .await
            .context("fetching explicit HVDC barrier node IDs")?
    };
    let dc_blocked_nodes: HashSet<i64> = dc_blocked_node_rows.into_iter().collect();

    let conv_poly_node_rows: Vec<i64> = if has_slim_ways {
        sqlx::query_scalar(
            "SELECT pt.osm_id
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
               AND w.nodes[(dp).path[1]] IS NOT NULL",
        )
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching opaque converter polygon barrier node IDs")?
    } else {
        sqlx::query_scalar(
            "SELECT pt.osm_id
             FROM tmp_conv_polys cp
             JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
             WHERE pt.osm_type = 'N'",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching opaque converter polygon barrier node IDs")?
    };
    let mut blocked_nodes = dc_blocked_nodes.clone();
    blocked_nodes.extend(conv_poly_node_rows);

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

    // 2. Fetch active power=circuit and legacy route=power relations (when the
    //    table exists) before loading lines so untagged-voltage member ways
    //    (`max_voltage IS NULL`) can inherit their circuit's >=40 kV voltage.
    let has_circuits: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_circuit') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking power_circuit")?;

    let mut circuits: Vec<CircuitRelation> = Vec::new();
    let mut circuit_way_voltage: HashMap<i64, i32> = HashMap::new();
    if has_circuits {
        let circuit_rows = sqlx::query(
            "SELECT
                 pc.osm_id,
                 pc.kind,
                 pc.normally_open,
                 pc.transmission_system,
                 pc.max_voltage,
                 pc.frequency,
                 pc.is_dc,
                 CASE
                     WHEN pc.members IS NOT NULL THEN COALESCE(
                         (
                             SELECT array_agg(DISTINCT (m->>'id')::bigint)
                             FROM jsonb_array_elements(pc.members) AS m
                             WHERE m->>'type' = 'w'
                               AND COALESCE(lower(trim(m->>'role')), '') NOT IN (
                                   'substation', 'sub_station', 'plant', 'generator',
                                   'transformer', 'converter', 'switch', 'portal',
                                   'historic', 'disused', 'abandoned', 'proposed', 'construction'
                               )
                         ),
                         ARRAY[]::bigint[]
                     )
                     ELSE pc.way_ids
                 END AS way_ids
             FROM power_circuit pc
             WHERE NOT pc.disused
               AND NOT pc.construction
               AND array_length(pc.way_ids, 1) > 0",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching power_circuit relations")?;

        circuits.reserve(circuit_rows.len());
        for r in circuit_rows {
            let kind_str: &str = r.get("kind");
            let kind = match kind_str {
                "circuit" => CircuitKind::Circuit,
                "route" => CircuitKind::Route,
                _ => continue,
            };
            let way_ids: Vec<i64> = r.get("way_ids");
            if way_ids.is_empty() {
                continue;
            }
            let is_dc: bool = r.get("is_dc");
            let freq = if is_dc {
                LineFreq::Dc
            } else {
                classify_frequency(r.get::<Option<&str>, _>("frequency"))
            };
            let ts_non_bridging = r
                .get::<Option<&str>, _>("transmission_system")
                .map(str::trim)
                .is_some_and(|s| s.eq_ignore_ascii_case("switchable"));
            let normally_open = r.get::<bool, _>("normally_open") || ts_non_bridging;
            let max_voltage: Option<i32> = r.get("max_voltage");

            if !normally_open
                && !matches!(freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed)
                && let Some(v) = max_voltage
                && v >= CORE_MIN_VOLTAGE
            {
                for &wid in &way_ids {
                    circuit_way_voltage
                        .entry(wid)
                        .and_modify(|prev| *prev = (*prev).max(v))
                        .or_insert(v);
                }
            }

            circuits.push(CircuitRelation {
                osm_id: r.get("osm_id"),
                kind,
                normally_open,
                max_voltage,
                freq,
                way_ids,
            });
        }
    }

    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_circuit_voltage (
             osm_id          bigint PRIMARY KEY,
             circuit_voltage integer NOT NULL
         );",
    )
    .execute(&mut **conn)
    .await
    .context("creating tmp_circuit_voltage temp table")?;

    if !circuit_way_voltage.is_empty() {
        let mut prom_ids: Vec<i64> = Vec::with_capacity(circuit_way_voltage.len());
        let mut prom_vs: Vec<i32> = Vec::with_capacity(circuit_way_voltage.len());
        for (wid, v) in circuit_way_voltage {
            prom_ids.push(wid);
            prom_vs.push(v);
        }
        sqlx::query(
            "INSERT INTO tmp_circuit_voltage (osm_id, circuit_voltage)
             SELECT l.osm_id, u.v
             FROM UNNEST($1::bigint[], $2::int4[]) AS u(wid, v)
             JOIN power_line l ON l.osm_id = u.wid
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc
               AND NOT l.disused
               AND NOT l.construction
               AND NOT l.normally_open
               AND l.max_voltage IS NULL",
        )
        .bind(&prom_ids)
        .bind(&prom_vs)
        .execute(&mut **conn)
        .await
        .context("populating tmp_circuit_voltage for untagged circuit ways")?;
    }

    // 3. Fetch core AC transmission lines (>=40 kV, plus untagged-voltage ways
    //    promoted by an active >=40 kV AC circuit relation), excluding normally-open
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
               )
             UNION ALL
             SELECT
                 l.osm_id,
                 cv.circuit_voltage AS max_voltage,
                 l.frequency,
                 ST_Length(l.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(l.geom), 4326)))) / 1000.0 AS length_km,
                 ST_X(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lon,
                 ST_Y(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lat,
                 w.nodes
             FROM tmp_circuit_voltage cv
             JOIN power_line l ON l.osm_id = cv.osm_id
             LEFT JOIN planet_osm_ways w ON w.id = l.osm_id
             WHERE NOT EXISTS (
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
               )
             UNION ALL
             SELECT
                 l.osm_id,
                 cv.circuit_voltage AS max_voltage,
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
             FROM tmp_circuit_voltage cv
             JOIN power_line l ON l.osm_id = cv.osm_id
             WHERE NOT EXISTS (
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

    // 4. Fetch safe AC substation polygons touching >=40 kV AC endpoints
    //    (including untagged-voltage ways promoted via tmp_circuit_voltage).
    //    Probe power_polygon from line start/end points (tiny 30m bboxes instead of
    //    full line bboxes), and disable coarse polygon bridging whenever a yard has
    //    mapped internal wiring (an intersecting busbar/bay, a >=40 kV line/cable
    //    entirely covered by the polygon, or any normally-open line/barrier).
    //    Requiring >=40 kV + full containment for unlabeled lines avoids false
    //    positives from untagged internal lines or exterior transmission loopbacks
    //    whose endpoints re-enter the same coarse yard.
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
             UNION ALL
             SELECT l.osm_id, true AS is_start, ST_StartPoint(l.geom) AS pt
             FROM tmp_circuit_voltage cv
             JOIN power_line l ON l.osm_id = cv.osm_id
             UNION ALL
             SELECT l.osm_id, false AS is_start, ST_EndPoint(l.geom) AS pt
             FROM tmp_circuit_voltage cv
             JOIN power_line l ON l.osm_id = cv.osm_id
         ),
         sub_hits AS (
             SELECT
                 poly.osm_type,
                 poly.osm_id,
                 poly.geom,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start) AS way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start) AS way_is_start,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE ST_Intersects(poly.geom, e.pt)) AS inner_way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE ST_Intersects(poly.geom, e.pt)) AS inner_way_is_start
             FROM bulk_endpoints e
             JOIN power_polygon poly
               ON poly.kind = 'substation'
              AND NOT poly.disused
              AND NOT poly.construction
              AND NOT power_substation_has_any(poly.substation, ARRAY['converter', 'traction', 'transition'])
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
         ),
         sub_classified AS (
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
                               b.max_voltage >= $1
                               AND ST_Covers(s.geom, b.geom)
                           )
                       )
                 )
                 AND NOT EXISTS (
                     SELECT 1 FROM tmp_barrier_pts bp
                     WHERE bp.is_barrier
                       AND (
                           ST_Intersects(s.geom, bp.geom)
                           OR (bp.kind = 'converter' AND ST_DWithin(s.geom, bp.geom, 30))
                       )
                 ) AS bridge_lines,
                 s.way_ids,
                 s.way_is_start,
                 s.inner_way_ids,
                 s.inner_way_is_start
             FROM sub_hits s
         )
         SELECT
             osm_type,
             osm_id,
             bridge_lines,
             CASE
                 WHEN NOT bridge_lines AND inner_way_ids IS NOT NULL THEN inner_way_ids
                 ELSE way_ids
             END AS way_ids,
             CASE
                 WHEN NOT bridge_lines AND inner_way_ids IS NOT NULL THEN inner_way_is_start
                 ELSE way_is_start
             END AS way_is_start
         FROM sub_classified",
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
        has_slim_ways,
        lines,
        blocked_nodes,
        dc_blocked_nodes,
        crossing_nodes,
        substations,
        circuits,
    })
}

/// Compute synchronous AC grid membership from live PostGIS tables and
/// atomically diff-upsert `power_grid_membership` and `power_grid_stats`
/// without taking ACCESS EXCLUSIVE locks on Martin's read tables.
///
/// Acquires a session-level Postgres advisory lock (`GRID_SOLVE_ADVISORY_LOCK_KEY`)
/// so manual CLI runs and worker scheduled/accelerated runs never overlap.
/// Returns `Ok(None)` immediately if another session currently holds the lock.
pub async fn try_compute_and_store_grids(pool: &PgPool) -> Result<Option<GridRunSummary>> {
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for grid computation")?;

    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await
        .context("acquiring grid solver advisory lock")?;
    if !locked {
        info!("another compute-grids pass holds the advisory lock; skipping");
        return Ok(None);
    }

    let result = compute_and_store_grids_locked(&mut conn).await;

    if result.is_err() {
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
    }
    let unlock_res = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .execute(&mut *conn)
        .await;
    if let Err(err) = unlock_res {
        warn!(%err, "failed to release grid solver advisory lock; closing connection");
        let _ = conn.close().await;
    }

    result.map(Some)
}

/// Like [`try_compute_and_store_grids`], but returns an error if another
/// session already holds the solver advisory lock.
pub async fn compute_and_store_grids(pool: &PgPool) -> Result<GridRunSummary> {
    try_compute_and_store_grids(pool)
        .await?
        .context("another compute-grids pass is already running")
}

async fn compute_and_store_grids_locked(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<GridRunSummary> {
    let start = Instant::now();

    let solve_started_at: String = sqlx::query_scalar("SELECT now()::text")
        .fetch_one(&mut **conn)
        .await
        .context("capturing grid solve start timestamp")?;

    let GridGraph {
        has_slim_ways,
        lines,
        blocked_nodes,
        dc_blocked_nodes,
        crossing_nodes,
        substations,
        circuits,
    } = fetch_grid_graph(conn).await?;

    let fetch_ms = start.elapsed().as_millis();
    let solve_start = Instant::now();
    let mut solved = solve_grids(
        &lines,
        &blocked_nodes,
        &crossing_nodes,
        &substations,
        &circuits,
        GRID_SEEDS,
    );
    let solve_ms = solve_start.elapsed().as_millis();

    // 4. Stage memberships, split-way slices & stats, attach secondary features
    //    (<40 kV / untagged lines, plants, point substations/generators) in SQL
    //    without letting them bridge distinct transmission grids, then diff-upsert.
    sqlx::raw_sql(
        "CREATE TEMP TABLE power_grid_membership_stage (
             osm_type char(1) NOT NULL,
             osm_id   bigint NOT NULL,
             grid_id  text NOT NULL,
             grid_ids text[],
             PRIMARY KEY (osm_type, osm_id)
         );
         CREATE TEMP TABLE power_grid_line_split_raw (
             osm_id           bigint NOT NULL,
             part_idx         bigint NOT NULL,
             v_start          integer NOT NULL,
             v_end            integer NOT NULL,
             expected_npoints integer NOT NULL,
             grid_id          text,
             grid_ids         text[]
         );
         CREATE TEMP TABLE power_grid_line_split_stage (
             osm_id   bigint NOT NULL,
             part_idx bigint NOT NULL,
             grid_id  text,
             grid_ids text[],
             geom     geometry(LineString, 3857) NOT NULL,
             PRIMARY KEY (osm_id, part_idx)
         );
         CREATE TEMP TABLE power_grid_stats_stage (
             grid_id     text PRIMARY KEY,
             name        text,
             way_count   integer NOT NULL,
             approx_km   double precision NOT NULL,
             max_voltage integer
         );",
    )
    .execute(&mut **conn)
    .await
    .context("creating temp grid staging tables")?;

    let mut mem_tsv = String::with_capacity(solved.memberships.len() * 28);
    for m in &solved.memberships {
        mem_tsv.push(m.osm_type);
        mem_tsv.push('\t');
        mem_tsv.push_str(&m.osm_id.to_string());
        mem_tsv.push('\t');
        mem_tsv.push_str(&copy_escape(&m.grid_id));
        mem_tsv.push('\t');
        match &m.grid_ids {
            Some(ids) => mem_tsv.push_str(&copy_escape_text_array(ids)),
            None => mem_tsv.push_str("\\N"),
        }
        mem_tsv.push('\n');
    }

    let mut copy_mem = conn
        .copy_in_raw(
            "COPY power_grid_membership_stage (osm_type, osm_id, grid_id, grid_ids) FROM STDIN WITH (FORMAT text)",
        )
        .await
        .context("starting COPY into power_grid_membership_stage")?;
    copy_mem.send(mem_tsv.as_bytes()).await?;
    copy_mem.finish().await?;
    drop(mem_tsv);

    if !solved.line_splits.is_empty() {
        let mut split_tsv = String::with_capacity(solved.line_splits.len() * 48);
        for sp in &solved.line_splits {
            split_tsv.push_str(&sp.osm_id.to_string());
            split_tsv.push('\t');
            split_tsv.push_str(&sp.part_idx.to_string());
            split_tsv.push('\t');
            split_tsv.push_str(&sp.v_start.to_string());
            split_tsv.push('\t');
            split_tsv.push_str(&sp.v_end.to_string());
            split_tsv.push('\t');
            split_tsv.push_str(&sp.expected_npoints.to_string());
            split_tsv.push('\t');
            match &sp.grid_id {
                Some(gid) => split_tsv.push_str(&copy_escape(gid)),
                None => split_tsv.push_str("\\N"),
            }
            split_tsv.push('\t');
            match &sp.grid_ids {
                Some(ids) => split_tsv.push_str(&copy_escape_text_array(ids)),
                None => split_tsv.push_str("\\N"),
            }
            split_tsv.push('\n');
        }

        let mut copy_splits = conn
            .copy_in_raw(
                "COPY power_grid_line_split_raw (osm_id, part_idx, v_start, v_end, expected_npoints, grid_id, grid_ids) FROM STDIN WITH (FORMAT text)",
            )
            .await
            .context("starting COPY into power_grid_line_split_raw")?;
        copy_splits.send(split_tsv.as_bytes()).await?;
        copy_splits.finish().await?;
        drop(split_tsv);

        sqlx::raw_sql(
            "INSERT INTO power_grid_line_split_stage (osm_id, part_idx, grid_id, grid_ids, geom)
             SELECT
                 r.osm_id,
                 r.part_idx,
                 r.grid_id,
                 r.grid_ids,
                 ST_MakeLine(
                     ARRAY(
                         SELECT ST_PointN(l.geom, gs)
                         FROM generate_series(r.v_start, r.v_end) AS gs
                     )
                 ) AS geom
             FROM power_grid_line_split_raw r
             JOIN power_line l ON l.osm_id = r.osm_id
             WHERE ST_NPoints(l.geom) = r.expected_npoints
               AND r.v_start >= 1
               AND r.v_end > r.v_start
               AND r.v_end <= ST_NPoints(l.geom);",
        )
        .execute(&mut **conn)
        .await
        .context("materializing split line geometries")?;
    }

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
    // (a) <40 kV / untagged AC lines terminating at an unambiguous single-grid substation,
    // (b) plant polygons adjacent to labeled line/split-part endpoints (multi-grid allowed),
    // (c) point substations/plants/generators adjacent to labeled line/split-part endpoints
    //     (multi-grid allowed, e.g. switchable Tenaska gas turbines and multi-unit powerhouses).
    sqlx::raw_sql(
        "ANALYZE power_grid_membership_stage;
         ANALYZE power_grid_line_split_stage;
         ANALYZE power_grid_stats_stage;",
    )
    .execute(&mut **conn)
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
         WHERE m.grid_ids IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM power_grid_membership_stage ex
               WHERE ex.osm_type = 'W' AND ex.osm_id = l.osm_id
           )
           AND NOT EXISTS (
               SELECT 1 FROM power_grid_line_split_stage sp
               WHERE sp.osm_id = l.osm_id
           )
         GROUP BY l.osm_id
         HAVING count(DISTINCT m.grid_id) = 1
         ON CONFLICT (osm_type, osm_id) DO NOTHING",
    )
    .bind(CORE_MIN_VOLTAGE)
    .execute(&mut **conn)
    .await
    .context("attaching secondary <40 kV lines to grids")?;

    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_labeled_line_endpoints;
         CREATE TEMP TABLE tmp_labeled_line_endpoints AS
         WITH labeled_geoms AS (
             SELECT
                 unnest(COALESCE(m.grid_ids, ARRAY[m.grid_id])) AS grid_id,
                 l.geom
             FROM power_grid_membership_stage m
             JOIN power_line l
               ON m.osm_type = 'W' AND l.osm_id = m.osm_id
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc AND NOT l.disused AND NOT l.construction AND NOT l.normally_open
             UNION ALL
             SELECT
                 unnest(COALESCE(sp.grid_ids, ARRAY[sp.grid_id])) AS grid_id,
                 sp.geom
             FROM power_grid_line_split_stage sp
             WHERE sp.grid_id IS NOT NULL
         )
         SELECT grid_id, ST_StartPoint(geom) AS pt FROM labeled_geoms
         UNION ALL
         SELECT grid_id, ST_EndPoint(geom) AS pt FROM labeled_geoms;
         CREATE INDEX ON tmp_labeled_line_endpoints USING gist (pt);
         ANALYZE tmp_labeled_line_endpoints;",
    )
    .execute(&mut **conn)
    .await
    .context("materializing labeled line endpoints for secondary attachment")?;

    sqlx::query(
        "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id, grid_ids)
         SELECT
             osm_type,
             osm_id,
             grids[1],
             CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT
                 p.osm_type,
                 p.osm_id,
                 array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM tmp_labeled_line_endpoints e
             JOIN power_polygon p
               ON p.kind = 'plant'
              AND NOT p.disused
              AND NOT p.construction
              AND ST_DWithin(p.geom, e.pt, 50)
             GROUP BY p.osm_type, p.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO NOTHING",
    )
    .execute(&mut **conn)
    .await
    .context("attaching plant polygons to grids")?;

    // Non-bridging attachment for cable transition substations (`substation=transition`):
    // kept out of coarse Union-Find bridging so multi-circuit transition compounds never
    // merge independent circuits, while still inheriting grid_id/grid_ids from the AC
    // lines terminating in them.
    sqlx::query(
        "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id, grid_ids)
         SELECT
             osm_type,
             osm_id,
             grids[1],
             CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT
                 p.osm_type,
                 p.osm_id,
                 array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM tmp_labeled_line_endpoints e
             JOIN power_polygon p
               ON p.kind = 'substation'
              AND power_substation_has_any(p.substation, ARRAY['transition'])
              AND NOT p.disused
              AND NOT p.construction
              AND ST_DWithin(p.geom, e.pt, 15)
             GROUP BY p.osm_type, p.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO NOTHING",
    )
    .execute(&mut **conn)
    .await
    .context("attaching transition substation polygons to grids")?;

    sqlx::query(
        "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id, grid_ids)
         SELECT
             osm_type,
             osm_id,
             grids[1],
             CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT
                 pt.osm_type,
                 pt.osm_id,
                 array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM tmp_labeled_line_endpoints e
             JOIN power_point pt
               ON pt.kind IN ('substation', 'plant', 'generator')
              AND NOT pt.disused
              AND NOT pt.construction
              AND NOT power_substation_has_any(pt.substation, ARRAY['converter', 'traction'])
              AND ST_DWithin(pt.geom, e.pt, 30)
             WHERE NOT EXISTS (
                 SELECT 1 FROM power_grid_membership_stage ex
                 WHERE ex.osm_type = pt.osm_type AND ex.osm_id = pt.osm_id
             )
             GROUP BY pt.osm_type, pt.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO NOTHING",
    )
    .execute(&mut **conn)
    .await
    .context("attaching point substations, plants, and generators to grids")?;

    // (d) Post-solve intra-grid HVDC tagging: group active >=40 kV DC ways into
    //     DC corridors and tag every way in a corridor with `grid_id` iff every
    //     terminal endpoint connects unambiguously to the same single AC grid.
    macro_rules! hvdc_corridor_sql {
        ($dc_lines_cte:literal) => {
            concat!(
                $dc_lines_cte,
                "
                 dc_pts AS MATERIALIZED (
                     SELECT osm_id, true  AS is_start, start_pt AS pt FROM dc_lines
                     UNION ALL
                     SELECT osm_id, false AS is_start, end_pt   AS pt FROM dc_lines
                 ),
                 dc_subs AS MATERIALIZED (
                     SELECT DISTINCT
                         d.osm_id,
                         d.is_start,
                         poly.osm_type AS sub_type,
                         poly.osm_id   AS sub_id,
                         poly.geom     AS sub_geom
                     FROM dc_pts d
                     JOIN power_polygon poly
                       ON poly.kind = 'substation'
                      AND NOT poly.disused
                      AND NOT poly.construction
                      AND NOT power_substation_has_any(poly.substation, ARRAY['traction', 'transition'])
                      AND ST_DWithin(poly.geom, d.pt, 30)
                 ),
                 sub_grids AS MATERIALIZED (
                     SELECT
                         s.sub_type,
                         s.sub_id,
                         array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
                     FROM (SELECT DISTINCT sub_type, sub_id, sub_geom FROM dc_subs) s
                     JOIN tmp_labeled_line_endpoints e
                       ON ST_DWithin(s.sub_geom, e.pt, 30)
                     GROUP BY s.sub_type, s.sub_id
                 ),
                 pt_sub_grids AS MATERIALIZED (
                     SELECT
                         ds.osm_id,
                         ds.is_start,
                         array_agg(DISTINCT g ORDER BY g) AS grids
                     FROM dc_subs ds
                     JOIN sub_grids sg
                       ON sg.sub_type = ds.sub_type AND sg.sub_id = ds.sub_id
                     CROSS JOIN LATERAL unnest(sg.grids) AS g
                     GROUP BY ds.osm_id, ds.is_start
                 ),
                 pt_direct_grids AS (
                     SELECT
                         d.osm_id,
                         d.is_start,
                         array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
                     FROM dc_pts d
                     JOIN tmp_labeled_line_endpoints e
                       ON ST_DWithin(d.pt, e.pt, 50)
                     WHERE NOT EXISTS (
                         SELECT 1 FROM pt_sub_grids psg
                         WHERE psg.osm_id = d.osm_id AND psg.is_start = d.is_start
                     )
                     GROUP BY d.osm_id, d.is_start
                 ),
                 pt_grids AS (
                     SELECT osm_id, is_start, grids FROM pt_sub_grids
                     UNION ALL
                     SELECT osm_id, is_start, grids FROM pt_direct_grids
                 ),
                 pt_transitions AS (
                     SELECT DISTINCT ON (d.osm_id, d.is_start)
                         d.osm_id,
                         d.is_start,
                         poly.osm_type::text AS trans_type,
                         poly.osm_id         AS trans_id
                     FROM dc_pts d
                     JOIN power_polygon poly
                       ON poly.kind = 'substation'
                      AND NOT poly.disused
                      AND NOT poly.construction
                      AND power_substation_has_any(poly.substation, ARRAY['transition'])
                      AND ST_DWithin(poly.geom, d.pt, 30)
                     ORDER BY d.osm_id, d.is_start, ST_Distance(poly.geom, d.pt)
                 )
                 SELECT
                     dl.osm_id,
                     dl.nodes,
                     COALESCE(sg.grids, ARRAY[]::text[]) AS start_grids,
                     COALESCE(eg.grids, ARRAY[]::text[]) AS end_grids,
                     st.trans_type                       AS start_trans_type,
                     st.trans_id                         AS start_trans_id,
                     et.trans_type                       AS end_trans_type,
                     et.trans_id                         AS end_trans_id
                 FROM dc_lines dl
                 LEFT JOIN pt_grids sg ON sg.osm_id = dl.osm_id AND sg.is_start
                 LEFT JOIN pt_grids eg ON eg.osm_id = dl.osm_id AND NOT eg.is_start
                 LEFT JOIN pt_transitions st ON st.osm_id = dl.osm_id AND st.is_start
                 LEFT JOIN pt_transitions et ON et.osm_id = dl.osm_id AND NOT et.is_start"
            )
        };
    }

    let hvdc_sql: &'static str = if has_slim_ways {
        hvdc_corridor_sql!(
            "WITH dc_lines AS MATERIALIZED (
                 SELECT
                     l.osm_id,
                     ST_StartPoint(l.geom) AS start_pt,
                     ST_EndPoint(l.geom)   AS end_pt,
                     w.nodes               AS nodes
                 FROM power_line l
                 LEFT JOIN planet_osm_ways w ON w.id = l.osm_id
                 WHERE l.kind IN ('line', 'cable')
                   AND l.is_dc
                   AND NOT l.disused
                   AND NOT l.construction
                   AND NOT l.normally_open
                   AND l.max_voltage >= $1
             ),"
        )
    } else {
        hvdc_corridor_sql!(
            "WITH dc_lines AS MATERIALIZED (
                 SELECT
                     l.osm_id,
                     ST_StartPoint(l.geom) AS start_pt,
                     ST_EndPoint(l.geom)   AS end_pt,
                     ARRAY[
                         ((round(ST_X(ST_StartPoint(l.geom)) / 5.0)::bigint) << 32)
                             | (round(ST_Y(ST_StartPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint),
                         ((round(ST_X(ST_EndPoint(l.geom)) / 5.0)::bigint) << 32)
                             | (round(ST_Y(ST_EndPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint)
                     ] AS nodes
                 FROM power_line l
                 WHERE l.kind IN ('line', 'cable')
                   AND l.is_dc
                   AND NOT l.disused
                   AND NOT l.construction
                   AND NOT l.normally_open
                   AND l.max_voltage >= $1
             ),"
        )
    };
    let hvdc_rows = sqlx::query(hvdc_sql)
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching HVDC corridors for post-solve grid tagging")?;

    let parse_transition = |t: Option<String>, id: Option<i64>| -> Option<(char, i64)> {
        let ch = t?.chars().next()?;
        Some((ch, id?))
    };
    let hvdc_lines: Vec<HvdcLine> = hvdc_rows
        .into_iter()
        .map(|r| HvdcLine {
            osm_id: r.get("osm_id"),
            nodes: r.get::<Option<Vec<i64>>, _>("nodes").unwrap_or_default(),
            start_grids: r.get("start_grids"),
            end_grids: r.get("end_grids"),
            start_transition: parse_transition(r.get("start_trans_type"), r.get("start_trans_id")),
            end_transition: parse_transition(r.get("end_trans_type"), r.get("end_trans_id")),
        })
        .collect();

    let hvdc_assignments = resolve_intra_grid_hvdc(&hvdc_lines, &dc_blocked_nodes, &crossing_nodes);
    let hvdc_tagged = hvdc_assignments.len();
    if !hvdc_assignments.is_empty() {
        let hvdc_ids: Vec<i64> = hvdc_assignments.iter().map(|(id, _)| *id).collect();
        let hvdc_grids: Vec<String> = hvdc_assignments.into_iter().map(|(_, g)| g).collect();
        sqlx::query(
            "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id)
             SELECT 'W', u.osm_id, u.grid_id
             FROM unnest($1::bigint[], $2::text[]) AS u(osm_id, grid_id)
             ON CONFLICT (osm_type, osm_id) DO NOTHING",
        )
        .bind(&hvdc_ids)
        .bind(&hvdc_grids)
        .execute(&mut **conn)
        .await
        .context("staging intra-grid HVDC line memberships")?;
    }

    let staged_members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM power_grid_membership_stage")
            .fetch_one(&mut **conn)
            .await?;
    let staged_multi_grid_members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM power_grid_membership_stage WHERE grid_ids IS NOT NULL",
    )
    .fetch_one(&mut **conn)
    .await?;
    let staged_split_parts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM power_grid_line_split_stage")
            .fetch_one(&mut **conn)
            .await?;
    let staged_split_ways: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT osm_id) FROM power_grid_line_split_stage")
            .fetch_one(&mut **conn)
            .await?;

    // Diff-upsert inside a single transaction (zero ACCESS EXCLUSIVE lock, preserves table OID).
    sqlx::raw_sql(
        "BEGIN;
         DELETE FROM power_grid_membership m
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_membership_stage s
             WHERE s.osm_type = m.osm_type AND s.osm_id = m.osm_id
         );
         INSERT INTO power_grid_membership (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grid_id, grid_ids FROM power_grid_membership_stage
         ON CONFLICT (osm_type, osm_id) DO UPDATE
         SET grid_id  = EXCLUDED.grid_id,
             grid_ids = EXCLUDED.grid_ids
         WHERE power_grid_membership.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_grid_membership.grid_ids IS DISTINCT FROM EXCLUDED.grid_ids;

         DELETE FROM power_grid_line_split sp
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_line_split_stage s
             WHERE s.osm_id = sp.osm_id AND s.part_idx = sp.part_idx
         );
         INSERT INTO power_grid_line_split (osm_id, part_idx, grid_id, grid_ids, geom)
         SELECT osm_id, part_idx, grid_id, grid_ids, geom FROM power_grid_line_split_stage
         ON CONFLICT (osm_id, part_idx) DO UPDATE
         SET grid_id  = EXCLUDED.grid_id,
             grid_ids = EXCLUDED.grid_ids,
             geom     = EXCLUDED.geom
         WHERE power_grid_line_split.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_grid_line_split.grid_ids IS DISTINCT FROM EXCLUDED.grid_ids
            OR NOT ST_OrderingEquals(power_grid_line_split.geom, EXCLUDED.geom);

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
    .execute(&mut **conn)
    .await
    .context("swapping grid membership, splits, and stats")?;

    if sqlx::query_scalar::<_, bool>("SELECT to_regclass('public.power_grid_dirty') IS NOT NULL")
        .fetch_one(&mut **conn)
        .await
        .unwrap_or(false)
    {
        sqlx::query("DELETE FROM power_grid_dirty WHERE dirty_at <= $1::timestamptz")
            .bind(&solve_started_at)
            .execute(&mut **conn)
            .await
            .context("draining processed power_grid_dirty rows")?;
    }

    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_barrier_pts, tmp_conv_barrier_nodes,
                              tmp_conv_polys, tmp_dc_subs, tmp_circuit_voltage,
                              tmp_labeled_line_endpoints,
                              power_grid_membership_stage,
                              power_grid_line_split_raw,
                              power_grid_line_split_stage,
                              power_grid_stats_stage;
         ANALYZE power_grid_membership;
         ANALYZE power_grid_line_split;
         ANALYZE power_grid_stats;",
    )
    .execute(&mut **conn)
    .await
    .context("cleaning up temp tables and analyzing grid tables")?;

    let elapsed_ms = start.elapsed().as_millis() as u64;
    solved.memberships.clear();
    solved.line_splits.clear();

    let top_summary: Vec<String> = solved
        .stats
        .iter()
        .take(10)
        .map(|s| format!("{}({}w/{:.0}km)", s.grid_id, s.way_count, s.approx_km))
        .collect();

    info!(
        bulk_lines = lines.len(),
        safe_subs = substations.len(),
        circuits = circuits.len(),
        multi_circuit_ways = solved.multi_circuit_ways,
        open_circuit_ways = solved.open_circuit_ways,
        circuit_partitioned_nodes = solved.circuit_partitioned_nodes,
        grids = solved.stats.len(),
        members = staged_members,
        hvdc_tagged,
        multi_grid_members = staged_multi_grid_members,
        split_ways = staged_split_ways,
        split_parts = staged_split_parts,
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

        let out = solve_grids(
            &lines,
            &converter_nodes,
            &HashSet::new(),
            &subs,
            &[],
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);
        assert_eq!(out.freq_blocked_subs, 1);

        let by_key: HashMap<_, _> = out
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
        // Detailed dual-grid switchyard W5003 preserves isolation while reporting both grids
        assert_eq!(
            by_key.get(&('W', 5003)),
            Some(&(
                "ERCOT",
                Some(&["ERCOT".to_owned(), "Eastern".to_owned()][..])
            ))
        );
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
        let out = solve_grids(
            &lines,
            &HashSet::new(),
            &HashSet::new(),
            &[],
            &[],
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 1);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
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
            &[],
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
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

        let out = solve_grids(&lines, &blocked, &HashSet::new(), &subs, &[], GRID_SEEDS);
        assert_eq!(out.seed_collisions, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 20)), Some(&"CENACE-SIN"));
        assert_eq!(by_key.get(&('W', 30)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 7001)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 7002)), Some(&"Eastern"));
        // Cross-grid split ways (50, 60) emit split parts instead of a single whole-way row
        assert!(!by_key.contains_key(&('W', 50)));
        assert!(!by_key.contains_key(&('W', 60)));
        assert_eq!(
            out.line_splits,
            vec![
                LineSplitPart {
                    osm_id: 50,
                    part_idx: 0,
                    v_start: 1,
                    v_end: 3,
                    expected_npoints: 4,
                    grid_id: Some("ERCOT".to_owned()),
                    grid_ids: None,
                },
                LineSplitPart {
                    osm_id: 50,
                    part_idx: 1,
                    v_start: 3,
                    v_end: 4,
                    expected_npoints: 4,
                    grid_id: Some("CENACE-SIN".to_owned()),
                    grid_ids: None,
                },
                LineSplitPart {
                    osm_id: 60,
                    part_idx: 0,
                    v_start: 1,
                    v_end: 2,
                    expected_npoints: 3,
                    grid_id: Some("ERCOT".to_owned()),
                    grid_ids: None,
                },
                LineSplitPart {
                    osm_id: 60,
                    part_idx: 1,
                    v_start: 2,
                    v_end: 3,
                    expected_npoints: 3,
                    grid_id: Some("Eastern".to_owned()),
                    grid_ids: None,
                },
            ]
        );
        // Single-grid ring bus (70) stays in ERCOT and is emitted exactly once
        assert_eq!(by_key.get(&('W', 70)), Some(&"ERCOT"));
        assert_eq!(
            out.memberships
                .iter()
                .filter(|m| m.osm_type == 'W' && m.osm_id == 70)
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

        let out = solve_grids(&lines, &blocked, &HashSet::new(), &[], &[], GRID_SEEDS);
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

        let out = solve_grids(&lines, &HashSet::new(), &crossing, &[], &[], GRID_SEEDS);
        assert_eq!(out.seed_collisions, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 11)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 20)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 21)), Some(&"Eastern"));
    }

    #[test]
    fn crossing_node_routes_same_circuit_ways_without_merging_other_lines() {
        // Models a line split at a `line_management=cross` tower (node 777):
        //   - Double-circuit WECC way 30 (circuits 9001 & 9002) terminates at 777,
        //     splitting into short radial stub way 31 (circuit 9001 -> sub W5001)
        //     and way 32 (circuit 9002).
        //   - Perpendicular Eastern way 40 (circuit 9003) and un-circuited ERCOT
        //     way 50 pass straight through node 777.
        //   - Un-circuited stub way 60 also terminates at 777 and must NOT bridge.
        let mut stub_31 = make_line(
            31,
            Some(115_000),
            LineFreq::Hz60,
            47.70,
            -122.16,
            &[777, 310],
        );
        stub_31.length_km = 3.5;
        let mut stub_32 = make_line(
            32,
            Some(115_000),
            LineFreq::Hz60,
            47.69,
            -122.15,
            &[777, 320],
        );
        stub_32.length_km = 1.3;
        let mut uncircuited_stub = make_line(
            60,
            Some(115_000),
            LineFreq::Hz60,
            47.68,
            -122.14,
            &[777, 600],
        );
        uncircuited_stub.length_km = 1.0;

        let lines = vec![
            // Un-circuited WECC substation busbar feeding double-circuit way 30 at node 300
            make_line(
                29,
                Some(115_000),
                LineFreq::Hz60,
                35.95,
                -114.95,
                &[299, 300],
            ),
            make_line(
                30,
                Some(115_000),
                LineFreq::Hz60,
                47.685,
                -122.148,
                &[300, 777],
            ),
            stub_31,
            stub_32,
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
            uncircuited_stub,
        ];
        let subs = vec![SubstationBridge {
            osm_type: 'W',
            osm_id: 5001,
            bridge_lines: true,
            way_ends: vec![(31, Some(false))],
        }];
        let circuits = vec![
            make_circuit(
                9001,
                CircuitKind::Circuit,
                false,
                Some(115_000),
                LineFreq::Hz60,
                &[30, 31],
            ),
            make_circuit(
                9002,
                CircuitKind::Circuit,
                false,
                Some(115_000),
                LineFreq::Hz60,
                &[30, 32],
            ),
            make_circuit(
                9003,
                CircuitKind::Circuit,
                false,
                Some(230_000),
                LineFreq::Hz60,
                &[40],
            ),
        ];
        let crossing = HashSet::from([777]);

        let out = solve_grids(
            &lines,
            &HashSet::new(),
            &crossing,
            &subs,
            &circuits,
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 30)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 31)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 32)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 5001)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 40)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 50)), Some(&"ERCOT"));
        assert!(!by_key.contains_key(&('W', 60)));
    }

    #[test]
    fn circuit_relation_bridges_non_barrier_gaps_while_respecting_blocked_nodes() {
        // 1) Active power=circuit (9501) spans a non-barrier gap (e.g.
        //    substation=transition or unsnapped underground cable) between WECC
        //    way 10 and short radial stub way 11 -> substation W5001: bridged.
        // 2) Active legacy route=power (9502) spans a non-barrier gap between
        //    Eastern way 20 and short stub way 21: bridged identically.
        // 3) Circuit 9503 spans ERCOT way 30 and Eastern way 31, where way 30
        //    ends at a blocked normally_open switch (node 999): must NOT bridge.
        // 4) Circuit 9504 spans 50 Hz way 40 and 60 Hz way 41: frequency conflict
        //    must still block bridging.
        let mut wecc_stub = make_line(
            11,
            Some(115_000),
            LineFreq::Hz60,
            47.70,
            -122.16,
            &[110, 111],
        );
        wecc_stub.length_km = 2.5;
        let mut eastern_stub = make_line(
            21,
            Some(138_000),
            LineFreq::Hz60,
            40.10,
            -82.80,
            &[210, 211],
        );
        eastern_stub.length_km = 2.0;

        let lines = vec![
            make_line(
                10,
                Some(115_000),
                LineFreq::Hz60,
                35.95,
                -114.95,
                &[100, 101],
            ),
            wecc_stub,
            make_line(
                20,
                Some(138_000),
                LineFreq::Hz60,
                39.95,
                -82.99,
                &[200, 201],
            ),
            eastern_stub,
            make_line(
                30,
                Some(138_000),
                LineFreq::Hz60,
                30.65,
                -97.70,
                &[300, 999],
            ),
            make_line(
                31,
                Some(138_000),
                LineFreq::Hz60,
                39.96,
                -82.98,
                &[201, 310],
            ),
            make_line(
                40,
                Some(275_000),
                LineFreq::Hz50,
                35.68,
                139.76,
                &[400, 401],
            ),
            make_line(
                41,
                Some(275_000),
                LineFreq::Hz60,
                34.69,
                135.50,
                &[410, 411],
            ),
        ];
        let subs = vec![SubstationBridge {
            osm_type: 'W',
            osm_id: 5001,
            bridge_lines: true,
            way_ends: vec![(11, Some(false))],
        }];
        let circuits = vec![
            make_circuit(
                9501,
                CircuitKind::Circuit,
                false,
                Some(115_000),
                LineFreq::Hz60,
                &[10, 11],
            ),
            make_circuit(
                9502,
                CircuitKind::Route,
                false,
                Some(138_000),
                LineFreq::Hz60,
                &[20, 21],
            ),
            make_circuit(
                9503,
                CircuitKind::Circuit,
                false,
                Some(138_000),
                LineFreq::Hz60,
                &[30, 31],
            ),
            make_circuit(
                9504,
                CircuitKind::Circuit,
                false,
                Some(275_000),
                LineFreq::Unknown,
                &[40, 41],
            ),
        ];
        let blocked = HashSet::from([999]);

        let out = solve_grids(
            &lines,
            &blocked,
            &HashSet::new(),
            &subs,
            &circuits,
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 11)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 5001)), Some(&"WECC"));
        assert_eq!(by_key.get(&('W', 20)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 21)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 30)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 31)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 40)), Some(&"Japan-50Hz"));
        assert_eq!(by_key.get(&('W', 41)), Some(&"Japan-60Hz"));
    }

    fn make_circuit(
        osm_id: i64,
        kind: CircuitKind,
        normally_open: bool,
        max_voltage: Option<i32>,
        freq: LineFreq,
        way_ids: &[i64],
    ) -> CircuitRelation {
        CircuitRelation {
            osm_id,
            kind,
            normally_open,
            max_voltage,
            freq,
            way_ids: way_ids.to_vec(),
        }
    }

    #[test]
    fn multi_circuit_shared_pylon_isolates_grids_and_preserves_continuity() {
        // Models Laramie River Station / Rapid City DC Tie shared-pylon corridors:
        //   Eastern (C1): way 10 -> shared ways 30, 31 -> way 11 -> un-circuited way 12
        //   WECC    (C2): way 20 -> shared ways 30, 31 -> way 21 -> un-circuited way 22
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
            // Two consecutive multi-circuit shared-pylon spans with interior pylon
            // nodes (390, 391) — interior nodes of a multi-circuit way must never
            // short its distinct circuits together, even if an un-circuited tap
            // (way 32) touches an interior node (390).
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
        let circuits = vec![
            make_circuit(
                9001,
                CircuitKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[10, 30, 31, 11],
            ),
            make_circuit(
                9002,
                CircuitKind::Circuit,
                false,
                Some(230_000),
                LineFreq::Hz60,
                &[20, 30, 31, 21],
            ),
        ];

        let out = solve_grids(
            &lines,
            &HashSet::new(),
            &HashSet::new(),
            &[],
            &circuits,
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);
        assert_eq!(out.multi_circuit_ways, 2);
        assert_eq!(out.circuit_partitioned_nodes, 4);

        let by_key: HashMap<_, _> = out
            .memberships
            .iter()
            .map(|m| {
                (
                    (m.osm_type, m.osm_id),
                    (m.grid_id.as_str(), m.grid_ids.as_deref()),
                )
            })
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&("Eastern", None)));
        assert_eq!(by_key.get(&('W', 11)), Some(&("Eastern", None)));
        assert_eq!(by_key.get(&('W', 12)), Some(&("Eastern", None)));
        assert_eq!(by_key.get(&('W', 20)), Some(&("WECC", None)));
        assert_eq!(by_key.get(&('W', 21)), Some(&("WECC", None)));
        assert_eq!(by_key.get(&('W', 22)), Some(&("WECC", None)));
        // Dual-grid shared-pylon ways emit sorted grid_ids while keeping circuits isolated
        let dual = Some(&["Eastern".to_owned(), "WECC".to_owned()][..]);
        assert_eq!(by_key.get(&('W', 30)), Some(&("Eastern", dual)));
        assert_eq!(by_key.get(&('W', 31)), Some(&("Eastern", dual)));
        assert!(out.line_splits.is_empty());
    }

    #[test]
    fn single_grid_multi_circuit_line_connects_to_uncircuited_substation_portal() {
        // Double-circuit line (way 30) in Eastern terminates at portal node 500
        // where un-circuited substation bays (ways 40, 41) connect to an Eastern
        // busbar (way 42). Neither C1 nor C2 routes across node 500, so the
        // solver falls back to standard node bridging and keeps the corridor intact.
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
        ];
        let circuits = vec![
            make_circuit(
                9101,
                CircuitKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[30],
            ),
            make_circuit(
                9102,
                CircuitKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[30],
            ),
        ];

        let out = solve_grids(
            &lines,
            &HashSet::new(),
            &HashSet::new(),
            &[],
            &circuits,
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);
        assert_eq!(out.multi_circuit_ways, 1);
        assert_eq!(out.circuit_partitioned_nodes, 0);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        for wid in [30, 40, 41, 42] {
            assert_eq!(by_key.get(&('W', wid)), Some(&"Eastern"));
        }
        // Way 30 is emitted once and counted once in stats (4 ways, 80.0 km total)
        let eastern = out.stats.iter().find(|s| s.grid_id == "Eastern").unwrap();
        assert_eq!(eastern.way_count, 4);
        assert!((eastern.approx_km - 80.0).abs() < 1e-6);
    }

    #[test]
    fn single_circuit_t_tap_and_utility_handoff_stay_connected() {
        // Two single-circuit relations (C1 on way 10, C2 on way 11) meet at a
        // T-tap / utility border tower (node 101) with no multi-circuit way:
        // they must stay electrically connected.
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
                11,
                Some(345_000),
                LineFreq::Hz60,
                40.00,
                -82.90,
                &[101, 102],
            ),
        ];
        let circuits = vec![
            make_circuit(
                9201,
                CircuitKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[10],
            ),
            make_circuit(
                9202,
                CircuitKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[11],
            ),
        ];

        let out = solve_grids(
            &lines,
            &HashSet::new(),
            &HashSet::new(),
            &[],
            &circuits,
            GRID_SEEDS,
        );
        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 11)), Some(&"Eastern"));
    }

    #[test]
    fn normally_open_circuit_blocks_tie_line_and_only_open_circuit_on_shared_pylon() {
        // 1) Single-circuit tie way 50 between ERCOT (way 10) and Eastern (way 20)
        //    is tagged normally_open via circuit C_open1 -> isolates ERCOT & Eastern.
        // 2) Shared pylon way 60 carries BOTH active Eastern circuit C_active
        //    (way 20 -> way 60 -> way 21) AND normally-open circuit C_open2
        //    (way 60 -> way 61 -> ERCOT way 10). Active Eastern circuit stays
        //    continuous across way 60 while the open leg (way 61) does not bridge.
        let lines = vec![
            make_line(
                10,
                Some(345_000),
                LineFreq::Hz60,
                30.65,
                -97.70,
                &[100, 101],
            ),
            make_line(
                50,
                Some(345_000),
                LineFreq::Hz60,
                35.00,
                -90.00,
                &[101, 201],
            ),
            make_line(
                20,
                Some(345_000),
                LineFreq::Hz60,
                39.95,
                -82.99,
                &[200, 201],
            ),
            make_line(
                60,
                Some(345_000),
                LineFreq::Hz60,
                39.96,
                -82.98,
                &[201, 202],
            ),
            make_line(
                21,
                Some(345_000),
                LineFreq::Hz60,
                39.97,
                -82.97,
                &[202, 203],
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
        let circuits = vec![
            make_circuit(
                9301,
                CircuitKind::Circuit,
                true,
                Some(345_000),
                LineFreq::Hz60,
                &[50],
            ),
            make_circuit(
                9302,
                CircuitKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[20, 60, 21],
            ),
            make_circuit(
                9303,
                CircuitKind::Circuit,
                true,
                Some(345_000),
                LineFreq::Hz60,
                &[60, 61],
            ),
        ];

        let out = solve_grids(
            &lines,
            &HashSet::new(),
            &HashSet::new(),
            &[],
            &circuits,
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);
        assert_eq!(out.open_circuit_ways, 2);

        let by_key: HashMap<(char, i64), &str> = out
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), m.grid_id.as_str()))
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&"ERCOT"));
        assert_eq!(by_key.get(&('W', 20)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 60)), Some(&"Eastern"));
        assert_eq!(by_key.get(&('W', 21)), Some(&"Eastern"));
        assert!(!by_key.contains_key(&('W', 50)));
        assert!(!by_key.contains_key(&('W', 61)));
    }

    #[test]
    fn mixed_circuit_and_route_kinds_non_ac_filtering_and_interior_blocked_node_compose() {
        // 1) Shared pylon way 40 (with interior pylon 490) carries a modern
        //    power=circuit (9401, Eastern) and a legacy route=power (9402, ERCOT)
        //    -> both kinds must be honored together so Eastern and ERCOT stay isolated.
        // 2) Way 20 (230 kV AC in WECC) only has sub-40 kV distribution and 16.7 Hz
        //    traction circuit relations -> ignored so way 20 remains active in WECC.
        // 3) Multi-circuit way 30 (C_e, C_w) also contains interior blocked switch
        //    node 999 -> both circuits split across node 999 without leaking across.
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
                11,
                Some(345_000),
                LineFreq::Hz60,
                39.96,
                -82.98,
                &[101, 400],
            ),
            make_line(
                12,
                Some(345_000),
                LineFreq::Hz60,
                39.97,
                -82.97,
                &[401, 102],
            ),
            make_line(
                15,
                Some(138_000),
                LineFreq::Hz60,
                30.65,
                -97.70,
                &[500, 400],
            ),
            make_line(
                16,
                Some(138_000),
                LineFreq::Hz60,
                30.70,
                -97.60,
                &[401, 501],
            ),
            make_line(
                40,
                Some(345_000),
                LineFreq::Hz60,
                34.43,
                -100.22,
                &[400, 490, 401],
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
                &[102, 999, 201],
            ),
        ];
        let blocked = HashSet::from([999]);
        let circuits = vec![
            make_circuit(
                9401,
                CircuitKind::Circuit,
                false,
                Some(345_000),
                LineFreq::Hz60,
                &[10, 11, 40, 12, 30],
            ),
            make_circuit(
                9402,
                CircuitKind::Route,
                false,
                Some(138_000),
                LineFreq::Hz60,
                &[15, 40, 16],
            ),
            make_circuit(
                9403,
                CircuitKind::Circuit,
                false,
                Some(13_800),
                LineFreq::Hz60,
                &[20],
            ),
            make_circuit(
                9404,
                CircuitKind::Circuit,
                false,
                Some(110_000),
                LineFreq::Traction,
                &[20],
            ),
            make_circuit(
                9405,
                CircuitKind::Circuit,
                false,
                Some(230_000),
                LineFreq::Hz60,
                &[30],
            ),
        ];

        let out = solve_grids(
            &lines,
            &blocked,
            &HashSet::new(),
            &[],
            &circuits,
            GRID_SEEDS,
        );
        assert_eq!(out.seed_collisions, 0);
        assert_eq!(out.multi_circuit_ways, 2);

        let by_key: HashMap<_, _> = out
            .memberships
            .iter()
            .map(|m| {
                (
                    (m.osm_type, m.osm_id),
                    (m.grid_id.as_str(), m.grid_ids.as_deref()),
                )
            })
            .collect();
        assert_eq!(by_key.get(&('W', 10)), Some(&("Eastern", None)));
        assert_eq!(by_key.get(&('W', 11)), Some(&("Eastern", None)));
        assert_eq!(by_key.get(&('W', 12)), Some(&("Eastern", None)));
        assert_eq!(by_key.get(&('W', 15)), Some(&("ERCOT", None)));
        assert_eq!(by_key.get(&('W', 16)), Some(&("ERCOT", None)));
        assert_eq!(by_key.get(&('W', 20)), Some(&("WECC", None)));
        assert_eq!(
            by_key.get(&('W', 40)),
            Some(&(
                "ERCOT",
                Some(&["ERCOT".to_owned(), "Eastern".to_owned()][..])
            ))
        );
        // Way 30 is split across interior blocked switch 999 into Eastern (1..=2) and WECC (2..=3)
        assert!(!by_key.contains_key(&('W', 30)));
        assert_eq!(
            out.line_splits,
            vec![
                LineSplitPart {
                    osm_id: 30,
                    part_idx: 0,
                    v_start: 1,
                    v_end: 2,
                    expected_npoints: 3,
                    grid_id: Some("Eastern".to_owned()),
                    grid_ids: None,
                },
                LineSplitPart {
                    osm_id: 30,
                    part_idx: 1,
                    v_start: 2,
                    v_end: 3,
                    expected_npoints: 3,
                    grid_id: Some("WECC".to_owned()),
                    grid_ids: None,
                },
            ]
        );
    }

    #[test]
    fn partition_split_way_covers_multi_node_blocked_gaps_and_coalesces_same_grid() {
        // Nodes: [B0, B1, A, B2, B3, B, B4, C, B5, B6] (10 vertices, 1..=10)
        // Runs: (2,3)=ERCOT, (5,6)=Eastern, (7,8)=Eastern
        // Expected gap-free partition:
        //   [1..=2] None (leading double barrier B0->B1)
        //   [2..=4] ERCOT (B1->A->B2)
        //   [4..=5] None (interior double barrier B2->B3)
        //   [5..=9] Eastern (B3->B->B4->C->B5 coalesced across B4)
        //   [9..=10] None (trailing double barrier B5->B6)
        let runs = vec![(2, 3), (5, 6), (7, 8)];
        let run_grids = vec![
            vec!["ERCOT".to_owned()],
            vec!["Eastern".to_owned()],
            vec!["Eastern".to_owned()],
        ];
        let parts = partition_split_way(42, 10, &runs, &run_grids);
        assert_eq!(
            parts,
            vec![
                LineSplitPart {
                    osm_id: 42,
                    part_idx: 0,
                    v_start: 1,
                    v_end: 2,
                    expected_npoints: 10,
                    grid_id: None,
                    grid_ids: None,
                },
                LineSplitPart {
                    osm_id: 42,
                    part_idx: 1,
                    v_start: 2,
                    v_end: 4,
                    expected_npoints: 10,
                    grid_id: Some("ERCOT".to_owned()),
                    grid_ids: None,
                },
                LineSplitPart {
                    osm_id: 42,
                    part_idx: 2,
                    v_start: 4,
                    v_end: 5,
                    expected_npoints: 10,
                    grid_id: None,
                    grid_ids: None,
                },
                LineSplitPart {
                    osm_id: 42,
                    part_idx: 3,
                    v_start: 5,
                    v_end: 9,
                    expected_npoints: 10,
                    grid_id: Some("Eastern".to_owned()),
                    grid_ids: None,
                },
                LineSplitPart {
                    osm_id: 42,
                    part_idx: 4,
                    v_start: 9,
                    v_end: 10,
                    expected_npoints: 10,
                    grid_id: None,
                    grid_ids: None,
                },
            ]
        );
        // Contiguity invariant: 1..=10 covered with no gaps or overlaps
        assert_eq!(parts.first().unwrap().v_start, 1);
        assert_eq!(parts.last().unwrap().v_end, 10);
        for w in parts.windows(2) {
            assert_eq!(w[0].v_end, w[1].v_start);
        }
    }

    #[test]
    fn copy_escape_text_array_escapes_quotes_and_backslashes() {
        assert_eq!(
            copy_escape_text_array(&["Eastern".to_owned(), "WECC".to_owned()]),
            "{\"Eastern\",\"WECC\"}"
        );
        assert_eq!(
            copy_escape_text_array(&["A\"B".to_owned(), "C\\D".to_owned()]),
            "{\"A\\\\\"B\",\"C\\\\\\\\D\"}"
        );
    }

    #[test]
    fn resolve_intra_grid_hvdc_tags_only_unambiguous_same_grid_corridors() {
        let g = |ids: &[&str]| ids.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let blocked: HashSet<i64> = [100, 200, 300, 400].into_iter().collect();
        let crossing: HashSet<i64> = HashSet::new();

        let hvdc_lines = vec![
            // 1. Multi-way intra-grid HVDC corridor (WECC <-> WECC via transition station)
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
            // 2. Inter-grid HVDC corridor sharing converter node 100 (WECC <-> Eastern) -> untagged
            HvdcLine {
                osm_id: 4,
                nodes: vec![100, 300],
                start_grids: g(&["WECC"]),
                end_grids: g(&["Eastern"]),
                start_transition: None,
                end_transition: None,
            },
            // 3. Offshore / one-ended HVDC (RGCE <-> none) -> untagged
            HvdcLine {
                osm_id: 5,
                nodes: vec![400, 401],
                start_grids: g(&["RGCE"]),
                end_grids: g(&[]),
                start_transition: None,
                end_transition: None,
            },
            // 4. Back-to-back DC bus inside a dual-grid converter polygon -> untagged
            HvdcLine {
                osm_id: 6,
                nodes: vec![500, 501],
                start_grids: g(&["Eastern", "WECC"]),
                end_grids: g(&["Eastern", "WECC"]),
                start_transition: None,
                end_transition: None,
            },
            // 5. 3-terminal intra-grid HVDC (SGCC, SGCC, SGCC) -> all 3 ways tagged SGCC
            HvdcLine {
                osm_id: 7,
                nodes: vec![600, 610],
                start_grids: g(&["SGCC"]),
                end_grids: g(&[]),
                start_transition: None,
                end_transition: None,
            },
            HvdcLine {
                osm_id: 8,
                nodes: vec![610, 601],
                start_grids: g(&[]),
                end_grids: g(&["SGCC"]),
                start_transition: None,
                end_transition: None,
            },
            HvdcLine {
                osm_id: 9,
                nodes: vec![610, 602],
                start_grids: g(&[]),
                end_grids: g(&["SGCC"]),
                start_transition: None,
                end_transition: None,
            },
            // 6. 3-terminal mixed HVDC (SGCC, SGCC, CSG) -> untagged
            HvdcLine {
                osm_id: 10,
                nodes: vec![700, 710],
                start_grids: g(&["SGCC"]),
                end_grids: g(&[]),
                start_transition: None,
                end_transition: None,
            },
            HvdcLine {
                osm_id: 11,
                nodes: vec![710, 701],
                start_grids: g(&[]),
                end_grids: g(&["SGCC"]),
                start_transition: None,
                end_transition: None,
            },
            HvdcLine {
                osm_id: 12,
                nodes: vec![710, 702],
                start_grids: g(&[]),
                end_grids: g(&["CSG"]),
                start_transition: None,
                end_transition: None,
            },
            // 7. Intra-grid HVDC whose converter yards also have local unbridged AC stubs
            //    (models Belo Monte / Talcher-Kolar) -> intersection is uniquely ONS-SIN
            HvdcLine {
                osm_id: 13,
                nodes: vec![800, 801],
                start_grids: g(&["#515552867", "#515552868", "ONS-SIN"]),
                end_grids: g(&["#1102666544", "ONS-SIN"]),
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
                (7, "SGCC".to_owned()),
                (8, "SGCC".to_owned()),
                (9, "SGCC".to_owned()),
                (13, "ONS-SIN".to_owned()),
            ]
        );
    }
}
