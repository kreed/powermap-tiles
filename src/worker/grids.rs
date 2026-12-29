use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{PgPool, Row};
use tracing::{info, warn};

use super::circuits::{
    BarrierKind, CircuitSolveOutput, LineInput, MappedCircuitInput, MappedRelationKind, OpenReason,
    SolvedCircuitKind, SolvedCircuitMember, SubstationInput, SubstationMode, solve_circuits,
};
use super::seams::{
    SeamAnchor, SeamCut, SeamElement, circuit_min_dist_to_point, find_weighted_circuit_seams,
};

/// Minimum transmission voltage (Volts) for edges in the core synchronous
/// Union-Find graph — matches the 40 kV `line` / `minor_line` threshold in
/// `flex/power.lua` and `power_line_40kv_idx`. Keeping <40 kV and untagged
/// external lines in the non-bridging secondary pass avoids distribution
/// feeders bridging distinct interconnections.
pub(crate) const CORE_MIN_VOLTAGE: i32 = 40_000;

/// Session-level Postgres advisory lock key ("PMGRIDSL" in ASCII) ensuring
/// worker scheduled/accelerated runs and manual `compute-grids` CLI runs
/// never execute concurrently.
pub const GRID_SOLVE_ADVISORY_LOCK_KEY: i64 = 0x504D_4752_4944_534C;

/// Minimum corridor length (km) for an unseeded connected component to receive
/// a deterministic `#<osm_id>` grid identifier (drops isolated substation busbar stubs).
const MIN_UNNAMED_KM: f64 = 10.0;

/// Maximum weighted min-cut corridors persisted per colliding seed pair.
const MAX_PERSISTED_SEAM_CORRIDORS: usize = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

    // Aggregate per-component way count, length, max_voltage, and deterministic
    // anchor way OSM ID without double-counting shared-pylon ways in the same grid.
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
            let dist = circuit_min_dist_to_point(c, lines, &way_to_idx, seed.lat, seed.lon);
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
    // Group first hop of each (seed_a, seed_b, corridor_idx) into a compact array.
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

    // Detect colliding seeds & compute weighted min-cut seam corridors automatically.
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
            let anchor_a = SeamAnchor::from_seed(seed_a);
            let anchor_b = SeamAnchor::from_seed(seed_b);
            let cut = find_weighted_circuit_seams(
                circuit_out,
                lines,
                &mut topo,
                root,
                &anchor_a,
                &anchor_b,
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

    // Assign final (grid_id, display_name) to qualifying components in deterministic order.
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
        let (grid_id, name, colliding_seeds) = if let Some(seeds_here) = topo.root_seeds.get(&root) {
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

    // Assign scalar `grid_id` directly onto each active AC solved circuit.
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

    // Project child feature memberships & split-way parts from solved circuits.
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
                resolve_circuit_grid_set(
                    circuit_out.run_circuits[rs].into_iter(),
                    &circuit_grid_ids,
                )
            } else {
                resolve_circuit_grid_set(
                    circuit_out.line_circuits[li].iter().copied(),
                    &circuit_grid_ids,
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

        // Unmapped way split by interior barrier(s): check whether runs diverge in
        // grid OR circuit.
        let run_cids: Vec<Option<i64>> = circuit_out.run_circuits[rs..re].to_vec();
        let run_grids: Vec<Vec<String>> = run_cids
            .iter()
            .map(|&cid| resolve_circuit_grid_set(cid.into_iter(), &circuit_grid_ids))
            .collect();

        let all_same_grid = run_grids.iter().all(|g| g == &run_grids[0]);
        let all_same_circuit = run_cids.iter().all(|c| c == &run_cids[0]);

        if all_same_grid && all_same_circuit {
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
        let grids = resolve_circuit_grid_set(cids.iter().copied(), &circuit_grid_ids);
        if let (Some(grid_id), grid_ids) = split_grid_fields(grids) {
            memberships.push(GridMembership {
                osm_type: stype,
                osm_id: sid,
                grid_id,
                grid_ids,
            });
        }
    }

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

#[derive(Debug, Clone, Copy)]
pub struct GridRunSummary {
    pub grids: usize,
    pub members: usize,
    pub circuits: usize,
    pub collisions: usize,
    pub elapsed_ms: u64,
}

pub(crate) fn copy_escape(s: &str) -> String {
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

pub(crate) fn copy_escape_text_array(items: &[String]) -> String {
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

pub(crate) fn copy_f64_array(items: &[f64]) -> String {
    let mut out = String::from("{");
    for (i, v) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        use std::fmt::Write as _;
        let _ = write!(out, "{v:.5}");
    }
    out.push('}');
    out
}

pub(crate) struct CircuitGraphData {
    pub has_slim_ways: bool,
    pub lines: Vec<LineInput>,
    pub blocked_nodes: HashMap<i64, BarrierKind>,
    pub dc_blocked_nodes: HashSet<i64>,
    pub crossing_nodes: HashSet<i64>,
    pub substations: Vec<SubstationInput>,
    pub mapped_circuits: Vec<MappedCircuitInput>,
}

pub(crate) async fn fetch_circuit_graph(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<CircuitGraphData> {
    let has_slim_ways: bool =
        sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking planet_osm_ways")?;

    // 1. Materialize barriers, crossings, opaque converter yards, and HVDC-adjacent substations.
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_barrier_pts, tmp_conv_barrier_nodes,
                              tmp_conv_polys, tmp_dc_subs, tmp_fine_subs,
                              power_grid_membership_stage, power_grid_stats_stage,
                              power_solved_circuit_stage, power_solved_circuit_member_stage,
                              power_solved_circuit_edge_stage, power_grid_seams_raw,
                              power_grid_seams_stage, power_circuit_summary_stage;

         CREATE TEMP TABLE tmp_barrier_pts AS
         SELECT
             osm_type,
             osm_id,
             kind,
             CASE
                 WHEN kind = 'converter' THEN 'converter'
                 WHEN osm_type = 'N' AND normally_open AND kind = 'switch' THEN 'switch'
                 WHEN osm_type = 'N' AND normally_open AND kind IN ('insulator', 'portal', 'tower', 'pole') THEN 'jumper_no'
                 ELSE NULL
             END AS barrier_kind,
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

    let mut blocked_nodes: HashMap<i64, BarrierKind> = HashMap::new();
    let mut dc_blocked_nodes: HashSet<i64> = HashSet::new();

    let explicit_barriers = if has_slim_ways {
        sqlx::query(
            "SELECT osm_id AS nid, barrier_kind
             FROM tmp_barrier_pts
             WHERE osm_type = 'N' AND is_barrier
             UNION ALL
             SELECT nid, 'converter'::text AS barrier_kind
             FROM tmp_conv_barrier_nodes",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching explicit barrier node IDs")?
    } else {
        sqlx::query(
            "SELECT osm_id AS nid, barrier_kind
             FROM tmp_barrier_pts
             WHERE osm_type = 'N' AND is_barrier",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching explicit barrier node IDs")?
    };

    for r in explicit_barriers {
        let nid: i64 = r.get("nid");
        let kind_str: Option<&str> = r.get("barrier_kind");
        let bkind = match kind_str {
            Some("converter") => BarrierKind::Converter,
            Some("jumper_no") => BarrierKind::JumperNo,
            _ => BarrierKind::Switch,
        };
        dc_blocked_nodes.insert(nid);
        blocked_nodes.entry(nid).or_insert(bkind);
    }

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
    for nid in conv_poly_node_rows {
        blocked_nodes
            .entry(nid)
            .or_insert(BarrierKind::OpaqueConverterYard);
    }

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

    // 2. Fetch and classify active AC substations touching >=40 kV AC endpoints into
    //    `Coarse`, `Fine { has_barriers }`, or `NonBridging`, and materialize
    //    `tmp_fine_subs` so internal busbar/bay ways can be tagged with `in_substation`.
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
                 poly.substation,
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
             GROUP BY poly.osm_type, poly.osm_id, poly.substation, poly.geom
         ),
         sub_classified AS (
             SELECT
                 s.osm_type::text AS osm_type,
                 s.osm_id,
                 s.geom,
                 EXISTS (
                     SELECT 1 FROM power_line b
                     WHERE b.kind IN ('line', 'cable')
                       AND NOT b.disused
                       AND NOT b.construction
                       AND ST_Intersects(s.geom, b.geom)
                       AND (
                           COALESCE(b.line_subtype, '') IN ('busbar', 'bay')
                           OR (b.max_voltage >= $1 AND ST_Covers(s.geom, b.geom))
                       )
                 ) AS has_internal_wiring,
                 (
                     EXISTS (
                         SELECT 1 FROM power_line b
                         WHERE b.kind IN ('line', 'cable')
                           AND NOT b.disused
                           AND NOT b.construction
                           AND b.normally_open
                           AND ST_Intersects(s.geom, b.geom)
                     )
                     OR EXISTS (
                         SELECT 1 FROM tmp_barrier_pts bp
                         WHERE bp.is_barrier
                           AND (
                               ST_Intersects(s.geom, bp.geom)
                               OR (bp.kind = 'converter' AND ST_DWithin(s.geom, bp.geom, 30))
                           )
                     )
                 ) AS has_barriers,
                 s.way_ids,
                 s.way_is_start,
                 s.inner_way_ids,
                 s.inner_way_is_start
             FROM sub_hits s
         )
         SELECT
             sc.osm_type,
             sc.osm_id,
             pt.name,
             pt.max_voltage,
             pt.voltage_pretty,
             ST_Y(ST_Transform(ST_PointOnSurface(sc.geom), 4326)) AS lat,
             ST_X(ST_Transform(ST_PointOnSurface(sc.geom), 4326)) AS lon,
             ST_XMin(ST_Transform(ST_Envelope(sc.geom), 4326)) AS west,
             ST_YMin(ST_Transform(ST_Envelope(sc.geom), 4326)) AS south,
             ST_XMax(ST_Transform(ST_Envelope(sc.geom), 4326)) AS east,
             ST_YMax(ST_Transform(ST_Envelope(sc.geom), 4326)) AS north,
             sc.has_internal_wiring,
             sc.has_barriers,
             CASE
                 WHEN (sc.has_internal_wiring OR sc.has_barriers) AND sc.inner_way_ids IS NOT NULL
                 THEN sc.inner_way_ids
                 ELSE sc.way_ids
             END AS way_ids,
             CASE
                 WHEN (sc.has_internal_wiring OR sc.has_barriers) AND sc.inner_way_ids IS NOT NULL
                 THEN sc.inner_way_is_start
                 ELSE sc.way_is_start
             END AS way_is_start
         FROM sub_classified sc
         LEFT JOIN power_point pt
           ON pt.osm_type = sc.osm_type::char(1) AND pt.osm_id = sc.osm_id",
    )
    .bind(CORE_MIN_VOLTAGE)
    .fetch_all(&mut **conn)
    .await
    .context("fetching and classifying AC substations")?;

    let mut substations: Vec<SubstationInput> = Vec::with_capacity(sub_rows.len());
    let mut fine_sub_types: Vec<String> = Vec::new();
    let mut fine_sub_ids: Vec<i64> = Vec::new();

    for r in sub_rows {
        let osm_type_str: String = r.get("osm_type");
        let Some(osm_type) = osm_type_str.chars().next() else {
            continue;
        };
        let osm_id: i64 = r.get("osm_id");
        let has_internal_wiring: bool = r.get("has_internal_wiring");
        let has_barriers: bool = r.get("has_barriers");
        let mode = if has_internal_wiring || has_barriers {
            fine_sub_types.push(osm_type_str.clone());
            fine_sub_ids.push(osm_id);
            SubstationMode::Fine { has_barriers }
        } else {
            SubstationMode::Coarse
        };
        let way_ids: Vec<i64> = r.get("way_ids");
        let way_is_start: Vec<bool> = r.get("way_is_start");
        let way_ends: Vec<(i64, Option<bool>)> = way_ids
            .into_iter()
            .zip(way_is_start)
            .map(|(w, s)| (w, Some(s)))
            .collect();
        let lat: f64 = r.get::<Option<f64>, _>("lat").unwrap_or(0.0);
        let lon: f64 = r.get::<Option<f64>, _>("lon").unwrap_or(0.0);
        let bbox = [
            r.get::<Option<f64>, _>("west").unwrap_or(lon),
            r.get::<Option<f64>, _>("south").unwrap_or(lat),
            r.get::<Option<f64>, _>("east").unwrap_or(lon),
            r.get::<Option<f64>, _>("north").unwrap_or(lat),
        ];

        substations.push(SubstationInput {
            osm_type,
            osm_id,
            name: r.get("name"),
            max_voltage: r.get("max_voltage"),
            voltage_pretty: r.get("voltage_pretty"),
            lat,
            lon,
            bbox,
            mode,
            way_ends,
        });
    }

    // Materialize `tmp_fine_subs` for tagging internal busbar/bay ways with `in_substation`.
    sqlx::query(
        "CREATE TEMP TABLE tmp_fine_subs AS
         SELECT p.osm_type, p.osm_id, p.geom, ST_Area(p.geom) AS area
         FROM unnest($1::text[], $2::bigint[]) AS f(osm_type, osm_id)
         JOIN power_polygon p
           ON p.osm_type = f.osm_type::char(1) AND p.osm_id = f.osm_id",
    )
    .bind(&fine_sub_types)
    .bind(&fine_sub_ids)
    .execute(&mut **conn)
    .await
    .context("materializing tmp_fine_subs")?;
    sqlx::raw_sql(
        "CREATE INDEX ON tmp_fine_subs USING gist (geom);
         ANALYZE tmp_fine_subs;",
    )
    .execute(&mut **conn)
    .await
    .context("indexing tmp_fine_subs")?;

    // 3. Fetch active AC bulk lines (>=40 kV) PLUS internal busbars/bays inside fine
    //    substations (even when untagged for voltage), tagging internal ways with their
    //    owning fine substation polygon.
    let line_rows = if has_slim_ways {
        sqlx::query(
            "SELECT
                 l.osm_id,
                 l.max_voltage,
                 l.voltage_pretty,
                 l.frequency,
                 l.is_dc,
                 l.line_subtype,
                 l.operator,
                 ST_Length(l.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(l.geom), 4326)))) / 1000.0 AS length_km,
                 ST_X(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lon,
                 ST_Y(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lat,
                 ST_XMin(ST_Transform(ST_Envelope(l.geom), 4326)) AS west,
                 ST_YMin(ST_Transform(ST_Envelope(l.geom), 4326)) AS south,
                 ST_XMax(ST_Transform(ST_Envelope(l.geom), 4326)) AS east,
                 ST_YMax(ST_Transform(ST_Envelope(l.geom), 4326)) AS north,
                 w.nodes,
                 fs.sub_type,
                 fs.sub_id
             FROM power_line l
             LEFT JOIN planet_osm_ways w ON w.id = l.osm_id
             LEFT JOIN LATERAL (
                 SELECT f.osm_type::text AS sub_type, f.osm_id AS sub_id
                 FROM tmp_fine_subs f
                 WHERE ST_Intersects(f.geom, l.geom)
                   AND (
                       COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
                       OR ST_Covers(f.geom, l.geom)
                   )
                 ORDER BY f.area ASC
                 LIMIT 1
             ) fs ON true
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc
               AND NOT l.disused
               AND NOT l.construction
               AND NOT l.normally_open
               AND (
                   l.max_voltage >= $1
                   OR (
                       COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
                       AND fs.sub_id IS NOT NULL
                   )
               )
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
        .context("fetching AC bulk and fine-substation internal lines with planet_osm_ways")?
    } else {
        sqlx::query(
            "SELECT
                 l.osm_id,
                 l.max_voltage,
                 l.voltage_pretty,
                 l.frequency,
                 l.is_dc,
                 l.line_subtype,
                 l.operator,
                 ST_Length(l.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(l.geom), 4326)))) / 1000.0 AS length_km,
                 ST_X(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lon,
                 ST_Y(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lat,
                 ST_XMin(ST_Transform(ST_Envelope(l.geom), 4326)) AS west,
                 ST_YMin(ST_Transform(ST_Envelope(l.geom), 4326)) AS south,
                 ST_XMax(ST_Transform(ST_Envelope(l.geom), 4326)) AS east,
                 ST_YMax(ST_Transform(ST_Envelope(l.geom), 4326)) AS north,
                 ARRAY[
                     ((round(ST_X(ST_StartPoint(l.geom)) / 5.0)::bigint) << 32)
                         | (round(ST_Y(ST_StartPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint),
                     ((round(ST_X(ST_EndPoint(l.geom)) / 5.0)::bigint) << 32)
                         | (round(ST_Y(ST_EndPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint)
                 ] AS nodes,
                 fs.sub_type,
                 fs.sub_id
             FROM power_line l
             LEFT JOIN LATERAL (
                 SELECT f.osm_type::text AS sub_type, f.osm_id AS sub_id
                 FROM tmp_fine_subs f
                 WHERE ST_Intersects(f.geom, l.geom)
                   AND (
                       COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
                       OR ST_Covers(f.geom, l.geom)
                   )
                 ORDER BY f.area ASC
                 LIMIT 1
             ) fs ON true
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc
               AND NOT l.disused
               AND NOT l.construction
               AND NOT l.normally_open
               AND (
                   l.max_voltage >= $1
                   OR (
                       COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
                       AND fs.sub_id IS NOT NULL
                   )
               )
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
        .context("fetching AC bulk and fine-substation internal lines with endpoint fallback")?
    };

    let mut lines: Vec<LineInput> = Vec::with_capacity(line_rows.len());
    for r in line_rows {
        let freq_raw: Option<String> = r.get("frequency");
        let freq = classify_frequency(freq_raw.as_deref());
        if matches!(freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed) {
            continue;
        }
        let nodes: Vec<i64> = r.get::<Option<Vec<i64>>, _>("nodes").unwrap_or_default();
        let lat: f64 = r.get::<Option<f64>, _>("lat").unwrap_or(0.0);
        let lon: f64 = r.get::<Option<f64>, _>("lon").unwrap_or(0.0);
        let bbox = [
            r.get::<Option<f64>, _>("west").unwrap_or(lon),
            r.get::<Option<f64>, _>("south").unwrap_or(lat),
            r.get::<Option<f64>, _>("east").unwrap_or(lon),
            r.get::<Option<f64>, _>("north").unwrap_or(lat),
        ];
        let in_substation = match (
            r.get::<Option<String>, _>("sub_type"),
            r.get::<Option<i64>, _>("sub_id"),
        ) {
            (Some(t), Some(id)) => t.chars().next().map(|ch| (ch, id)),
            _ => None,
        };
        lines.push(LineInput {
            osm_id: r.get("osm_id"),
            max_voltage: r.get("max_voltage"),
            voltage_pretty: r.get("voltage_pretty"),
            freq,
            frequency_raw: freq_raw,
            is_dc: r.get("is_dc"),
            line_subtype: r.get("line_subtype"),
            operator: r.get("operator"),
            length_km: r.get::<Option<f64>, _>("length_km").unwrap_or(0.0).max(0.0),
            lat,
            lon,
            bbox,
            nodes,
            in_substation,
        });
    }

    // 4. Fetch active power_circuit relations, expanding 1 level of nested child
    //    circuit relations (matching the circuit viewer semantics).
    let has_circuits: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_circuit') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking power_circuit")?;

    let mut mapped_circuits: Vec<MappedCircuitInput> = Vec::new();
    if has_circuits {
        let circuit_rows = sqlx::query(
            "WITH direct_members AS (
                 SELECT
                     c.osm_id AS circuit_id,
                     m->>'type' AS mtype,
                     (m->>'id')::bigint AS mid,
                     COALESCE(lower(trim(m->>'role')), '') AS role
                 FROM power_circuit c
                 CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
                 WHERE NOT c.disused AND NOT c.construction
             ),
             expanded_ways AS (
                 SELECT circuit_id, mid AS way_id
                 FROM direct_members
                 WHERE mtype = 'w'
                   AND role NOT IN (
                       'substation', 'sub_station', 'endpoint', 'plant', 'generator',
                       'transformer', 'converter', 'switch', 'portal',
                       'historic', 'disused', 'abandoned', 'proposed', 'construction'
                   )
                 UNION
                 SELECT dm.circuit_id, (cm->>'id')::bigint AS way_id
                 FROM direct_members dm
                 JOIN power_circuit child ON child.osm_id = dm.mid
                 CROSS JOIN LATERAL jsonb_array_elements(COALESCE(child.members, '[]'::jsonb)) AS cm
                 WHERE dm.mtype = 'r'
                   AND dm.role NOT IN (
                       'substation', 'sub_station', 'endpoint', 'plant', 'generator',
                       'transformer', 'converter', 'switch', 'portal',
                       'historic', 'disused', 'abandoned', 'proposed', 'construction'
                   )
                   AND cm->>'type' = 'w'
                   AND COALESCE(lower(trim(cm->>'role')), '') NOT IN (
                       'substation', 'sub_station', 'endpoint', 'plant', 'generator',
                       'transformer', 'converter', 'switch', 'portal',
                       'historic', 'disused', 'abandoned', 'proposed', 'construction'
                   )
             ),
             way_agg AS (
                 SELECT circuit_id, array_agg(DISTINCT way_id ORDER BY way_id) AS way_ids
                 FROM expanded_ways
                 GROUP BY circuit_id
             ),
             sub_agg AS (
                 SELECT
                     circuit_id,
                     array_agg(DISTINCT (CASE mtype WHEN 'w' THEN 'W' ELSE 'R' END || mid::text)) AS sub_refs
                 FROM direct_members
                 WHERE mtype IN ('w', 'r')
                   AND role IN ('substation', 'sub_station', 'endpoint')
                 GROUP BY circuit_id
             )
             SELECT
                 pc.osm_id,
                 pc.kind,
                 pc.normally_open,
                 pc.transmission_system,
                 pc.max_voltage,
                 pc.voltage_pretty,
                 pc.frequency,
                 pc.is_dc,
                 COALESCE(wa.way_ids, pc.way_ids, ARRAY[]::bigint[]) AS way_ids,
                 COALESCE(sa.sub_refs, ARRAY[]::text[]) AS sub_refs
             FROM power_circuit pc
             LEFT JOIN way_agg wa ON wa.circuit_id = pc.osm_id
             LEFT JOIN sub_agg sa ON sa.circuit_id = pc.osm_id
             WHERE NOT pc.disused
               AND NOT pc.construction
               AND (
                   COALESCE(array_length(wa.way_ids, 1), array_length(pc.way_ids, 1), 0) > 0
                   OR COALESCE(array_length(sa.sub_refs, 1), 0) > 0
               )",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching power_circuit relations")?;

        mapped_circuits.reserve(circuit_rows.len());
        for r in circuit_rows {
            let kind_str: &str = r.get("kind");
            let rel_kind = match kind_str {
                "circuit" => MappedRelationKind::Circuit,
                "route" => MappedRelationKind::Route,
                _ => continue,
            };
            let way_ids: Vec<i64> = r.get("way_ids");
            let sub_ref_strs: Vec<String> = r.get("sub_refs");
            let substation_refs: Vec<(char, i64)> = sub_ref_strs
                .iter()
                .filter_map(|s| {
                    let mut chars = s.chars();
                    let t = chars.next()?;
                    let id = chars.as_str().parse::<i64>().ok()?;
                    Some((t, id))
                })
                .collect();

            let is_dc: bool = r.get("is_dc");
            let freq_raw: Option<String> = r.get("frequency");
            let freq = if is_dc {
                LineFreq::Dc
            } else {
                classify_frequency(freq_raw.as_deref())
            };
            let tagged_open: bool = r.get("normally_open");
            let ts_switchable = r
                .get::<Option<&str>, _>("transmission_system")
                .map(str::trim)
                .is_some_and(|s| s.eq_ignore_ascii_case("switchable"));
            let normally_open = tagged_open || ts_switchable;
            let open_reason = if tagged_open {
                Some(OpenReason::TaggedOpen)
            } else if ts_switchable {
                Some(OpenReason::TaggedSwitchable)
            } else {
                None
            };

            mapped_circuits.push(MappedCircuitInput {
                osm_id: r.get("osm_id"),
                rel_kind,
                normally_open,
                open_reason,
                max_voltage: r.get("max_voltage"),
                voltage_pretty: r.get("voltage_pretty"),
                freq,
                frequency_raw: freq_raw,
                is_dc,
                way_ids,
                substation_refs,
            });
        }
    }

    Ok(CircuitGraphData {
        has_slim_ways,
        lines,
        blocked_nodes,
        dc_blocked_nodes,
        crossing_nodes,
        substations,
        mapped_circuits,
    })
}

/// Compute Stage 1 electrical connectivity (mapped + synthetic circuits &
/// substation buses) and Stage 2 synchronous AC grid membership + weighted
/// seams, then atomically diff-upsert all sidecar tables without taking
/// `ACCESS EXCLUSIVE` locks on Martin's read tables.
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

    let graph = fetch_circuit_graph(conn).await?;
    let fetch_ms = start.elapsed().as_millis();

    let stage1_start = Instant::now();
    let circuit_out = solve_circuits(
        &graph.lines,
        &graph.blocked_nodes,
        &graph.crossing_nodes,
        &graph.substations,
        &graph.mapped_circuits,
    );
    let stage1_ms = stage1_start.elapsed().as_millis();

    let stage2_start = Instant::now();
    let stage2 = solve_grids_from_circuits(&circuit_out, &graph.lines, GRID_SEEDS);
    let stage2_ms = stage2_start.elapsed().as_millis();

    // Stage all Stage 1 + Stage 2 tables in temp tables for fast COPY + atomic diff-upsert.
    sqlx::raw_sql(
        "CREATE TEMP TABLE power_solved_circuit_stage (
             circuit_id          bigint PRIMARY KEY,
             kind                text NOT NULL,
             is_synthetic        boolean NOT NULL,
             mode_reason         text,
             normally_open       boolean NOT NULL,
             open_reason         text,
             grid_id             text,
             substation_osm_type char(1),
             substation_osm_id   bigint,
             bus_index           integer,
             bus_count           integer,
             max_voltage         integer,
             voltage_pretty      text,
             frequency           text,
             is_dc               boolean NOT NULL,
             length_km           double precision NOT NULL,
             substation_names    text[],
             bbox                double precision[],
             anomaly_count       integer NOT NULL
         );
         CREATE TEMP TABLE power_solved_circuit_member_stage (
             circuit_id  bigint NOT NULL,
             member_kind char(1) NOT NULL,
             osm_type    char(1) NOT NULL,
             osm_id      bigint NOT NULL,
             part_idx    bigint NOT NULL,
             PRIMARY KEY (circuit_id, member_kind, osm_type, osm_id, part_idx)
         );
         CREATE TEMP TABLE power_solved_circuit_edge_stage (
             circuit_a    bigint NOT NULL,
             circuit_b    bigint NOT NULL,
             link_kind    text NOT NULL,
             via_osm_type char(1),
             via_osm_id   bigint NOT NULL,
             weight       integer NOT NULL,
             PRIMARY KEY (circuit_a, circuit_b, link_kind, via_osm_id)
         );
         CREATE TEMP TABLE power_grid_membership_stage (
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
             grid_ids         text[],
             circuit_id       bigint
         );
         CREATE TEMP TABLE power_grid_line_split_stage (
             osm_id      bigint NOT NULL,
             part_idx    bigint NOT NULL,
             grid_id     text,
             grid_ids    text[],
             circuit_ids text,
             circuits    text,
             geom        geometry(LineString, 3857) NOT NULL,
             PRIMARY KEY (osm_id, part_idx)
         );
         CREATE TEMP TABLE power_grid_stats_stage (
             grid_id         text PRIMARY KEY,
             name            text,
             way_count       integer NOT NULL,
             approx_km       double precision NOT NULL,
             max_voltage     integer,
             colliding_seeds text[],
             seams           jsonb
         );
         CREATE TEMP TABLE power_grid_seams_raw (
             seed_a       text NOT NULL,
             seed_b       text NOT NULL,
             corridor_idx integer NOT NULL,
             hop_idx      integer NOT NULL,
             element_kind text NOT NULL,
             circuit_id   bigint,
             osm_type     char(1),
             osm_id       bigint,
             reason       text NOT NULL,
             label        text,
             lat          double precision NOT NULL,
             lon          double precision NOT NULL,
             bbox         double precision[]
         );
         CREATE TEMP TABLE power_grid_seams_stage (
             seed_a       text NOT NULL,
             seed_b       text NOT NULL,
             corridor_idx integer NOT NULL,
             hop_idx      integer NOT NULL,
             element_kind text NOT NULL,
             circuit_id   bigint,
             osm_type     char(1),
             osm_id       bigint,
             reason       text NOT NULL,
             label        text,
             geom         geometry(Geometry, 3857) NOT NULL,
             bbox         double precision[],
             PRIMARY KEY (seed_a, seed_b, corridor_idx, hop_idx)
         );
         CREATE TEMP TABLE power_circuit_summary_stage (
             member_kind char(1) NOT NULL,
             osm_type    char(1) NOT NULL,
             osm_id      bigint NOT NULL,
             circuit_ids text NOT NULL,
             circuits    text NOT NULL,
             PRIMARY KEY (member_kind, osm_type, osm_id)
         );",
    )
    .execute(&mut **conn)
    .await
    .context("creating temp staging tables")?;

    // COPY power_solved_circuit_stage
    if !circuit_out.circuits.is_empty() {
        let mut tsv = String::with_capacity(circuit_out.circuits.len() * 96);
        for c in &circuit_out.circuits {
            use std::fmt::Write as _;
            let _ = write!(
                tsv,
                "{}\t{}\t{}\t",
                c.circuit_id,
                c.kind.as_str(),
                if c.kind.is_synthetic() { "t" } else { "f" }
            );
            match c.mode_reason {
                Some(mr) => tsv.push_str(mr.as_str()),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            tsv.push(if c.normally_open { 't' } else { 'f' });
            tsv.push('\t');
            match c.open_reason {
                Some(or) => tsv.push_str(or.as_str()),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match stage2.circuit_grid_ids.get(&c.circuit_id) {
                Some(gid) => tsv.push_str(&copy_escape(gid)),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.substation_osm_type {
                Some(t) => tsv.push(t),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.substation_osm_id {
                Some(id) => {
                    let _ = write!(tsv, "{id}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.bus_index {
                Some(v) => {
                    let _ = write!(tsv, "{v}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.bus_count {
                Some(v) => {
                    let _ = write!(tsv, "{v}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.max_voltage {
                Some(v) => {
                    let _ = write!(tsv, "{v}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match &c.voltage_pretty {
                Some(vp) => tsv.push_str(&copy_escape(vp)),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match &c.frequency_raw {
                Some(fr) => tsv.push_str(&copy_escape(fr)),
                None => tsv.push_str("\\N"),
            }
            let _ = write!(
                tsv,
                "\t{}\t{:.1}\t",
                if c.is_dc { "t" } else { "f" },
                c.length_km
            );
            if c.substation_names.is_empty() {
                tsv.push_str("\\N");
            } else {
                tsv.push_str(&copy_escape_text_array(&c.substation_names));
            }
            tsv.push('\t');
            tsv.push_str(&copy_f64_array(&c.bbox));
            let _ = writeln!(tsv, "\t{}", c.anomalies.len());
        }
        let mut copy = conn
            .copy_in_raw(
                "COPY power_solved_circuit_stage (
                     circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason,
                     grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count,
                     max_voltage, voltage_pretty, frequency, is_dc, length_km,
                     substation_names, bbox, anomaly_count
                 ) FROM STDIN WITH (FORMAT text)",
            )
            .await
            .context("starting COPY into power_solved_circuit_stage")?;
        copy.send(tsv.as_bytes()).await?;
        copy.finish().await?;
    }

    // COPY power_solved_circuit_member_stage (deduped across Stage 1 + Stage 2 split members)
    {
        let mut seen: HashSet<(i64, char, char, i64, i64)> =
            HashSet::with_capacity(circuit_out.members.len() + stage2.split_members.len());
        let mut tsv =
            String::with_capacity((circuit_out.members.len() + stage2.split_members.len()) * 32);
        for m in circuit_out.members.iter().chain(stage2.split_members.iter()) {
            if seen.insert((m.circuit_id, m.member_kind, m.osm_type, m.osm_id, m.part_idx)) {
                use std::fmt::Write as _;
                let _ = writeln!(
                    tsv,
                    "{}\t{}\t{}\t{}\t{}",
                    m.circuit_id, m.member_kind, m.osm_type, m.osm_id, m.part_idx
                );
            }
        }
        if !tsv.is_empty() {
            let mut copy = conn
                .copy_in_raw(
                    "COPY power_solved_circuit_member_stage (
                         circuit_id, member_kind, osm_type, osm_id, part_idx
                     ) FROM STDIN WITH (FORMAT text)",
                )
                .await
                .context("starting COPY into power_solved_circuit_member_stage")?;
            copy.send(tsv.as_bytes()).await?;
            copy.finish().await?;
        }
    }

    // COPY power_solved_circuit_edge_stage
    if !circuit_out.edges.is_empty() {
        let mut tsv = String::with_capacity(circuit_out.edges.len() * 40);
        for e in &circuit_out.edges {
            use std::fmt::Write as _;
            let _ = write!(
                tsv,
                "{}\t{}\t{}\t",
                e.circuit_a,
                e.circuit_b,
                e.link_kind.as_str()
            );
            match e.via_osm_type {
                Some(t) => tsv.push(t),
                None => tsv.push_str("\\N"),
            }
            let _ = writeln!(tsv, "\t{}\t{}", e.via_osm_id, e.weight);
        }
        let mut copy = conn
            .copy_in_raw(
                "COPY power_solved_circuit_edge_stage (
                     circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight
                 ) FROM STDIN WITH (FORMAT text)",
            )
            .await
            .context("starting COPY into power_solved_circuit_edge_stage")?;
        copy.send(tsv.as_bytes()).await?;
        copy.finish().await?;
    }

    // COPY power_grid_membership_stage
    if !stage2.memberships.is_empty() {
        let mut mem_tsv = String::with_capacity(stage2.memberships.len() * 28);
        for m in &stage2.memberships {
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
    }

    // COPY power_grid_line_split_raw & materialize split geometries
    if !stage2.line_splits.is_empty() {
        let mut split_tsv = String::with_capacity(stage2.line_splits.len() * 56);
        for sp in &stage2.line_splits {
            use std::fmt::Write as _;
            let _ = write!(
                split_tsv,
                "{}\t{}\t{}\t{}\t{}\t",
                sp.osm_id, sp.part_idx, sp.v_start, sp.v_end, sp.expected_npoints
            );
            match &sp.grid_id {
                Some(gid) => split_tsv.push_str(&copy_escape(gid)),
                None => split_tsv.push_str("\\N"),
            }
            split_tsv.push('\t');
            match &sp.grid_ids {
                Some(ids) => split_tsv.push_str(&copy_escape_text_array(ids)),
                None => split_tsv.push_str("\\N"),
            }
            split_tsv.push('\t');
            match sp.circuit_id {
                Some(cid) => {
                    let _ = writeln!(split_tsv, "{cid}");
                }
                None => split_tsv.push_str("\\N\n"),
            }
        }
        let mut copy_splits = conn
            .copy_in_raw(
                "COPY power_grid_line_split_raw (
                     osm_id, part_idx, v_start, v_end, expected_npoints, grid_id, grid_ids, circuit_id
                 ) FROM STDIN WITH (FORMAT text)",
            )
            .await
            .context("starting COPY into power_grid_line_split_raw")?;
        copy_splits.send(split_tsv.as_bytes()).await?;
        copy_splits.finish().await?;

        sqlx::raw_sql(
            "INSERT INTO power_grid_line_split_stage (
                 osm_id, part_idx, grid_id, grid_ids, circuit_ids, geom
             )
             SELECT
                 r.osm_id,
                 r.part_idx,
                 r.grid_id,
                 r.grid_ids,
                 CASE WHEN r.circuit_id IS NOT NULL THEN ';' || r.circuit_id::text || ';' END,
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

    // COPY power_grid_stats_stage
    if !stage2.stats.is_empty() {
        let mut stats_tsv = String::with_capacity(stage2.stats.len() * 80);
        for s in &stage2.stats {
            use std::fmt::Write as _;
            stats_tsv.push_str(&copy_escape(&s.grid_id));
            stats_tsv.push('\t');
            match &s.name {
                Some(name) => stats_tsv.push_str(&copy_escape(name)),
                None => stats_tsv.push_str("\\N"),
            }
            let _ = write!(stats_tsv, "\t{}\t{:.1}\t", s.way_count, s.approx_km);
            match s.max_voltage {
                Some(v) => {
                    let _ = write!(stats_tsv, "{v}");
                }
                None => stats_tsv.push_str("\\N"),
            }
            stats_tsv.push('\t');
            match &s.colliding_seeds {
                Some(cs) => stats_tsv.push_str(&copy_escape_text_array(cs)),
                None => stats_tsv.push_str("\\N"),
            }
            stats_tsv.push('\t');
            match &s.seams_json {
                Some(sj) => stats_tsv.push_str(&copy_escape(sj)),
                None => stats_tsv.push_str("\\N"),
            }
            stats_tsv.push('\n');
        }
        let mut copy_stats = conn
            .copy_in_raw(
                "COPY power_grid_stats_stage (
                     grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams
                 ) FROM STDIN WITH (FORMAT text)",
            )
            .await
            .context("starting COPY into power_grid_stats_stage")?;
        copy_stats.send(stats_tsv.as_bytes()).await?;
        copy_stats.finish().await?;
    }

    // COPY power_grid_seams_raw & materialize PostGIS geometries
    if !stage2.seams.is_empty() {
        let mut seams_tsv = String::with_capacity(stage2.seams.len() * 96);
        for row in &stage2.seams {
            use std::fmt::Write as _;
            let _ = write!(
                seams_tsv,
                "{}\t{}\t{}\t{}\t{}\t",
                copy_escape(&row.seed_a),
                copy_escape(&row.seed_b),
                row.corridor_idx,
                row.hop_idx,
                copy_escape(&row.element_kind),
            );
            match row.circuit_id {
                Some(cid) => {
                    let _ = write!(seams_tsv, "{cid}");
                }
                None => seams_tsv.push_str("\\N"),
            }
            seams_tsv.push('\t');
            match row.osm_type {
                Some(t) => seams_tsv.push(t),
                None => seams_tsv.push_str("\\N"),
            }
            seams_tsv.push('\t');
            match row.osm_id {
                Some(id) => {
                    let _ = write!(seams_tsv, "{id}");
                }
                None => seams_tsv.push_str("\\N"),
            }
            seams_tsv.push('\t');
            seams_tsv.push_str(&copy_escape(&row.reason));
            seams_tsv.push('\t');
            match &row.label {
                Some(l) => seams_tsv.push_str(&copy_escape(l)),
                None => seams_tsv.push_str("\\N"),
            }
            let _ = writeln!(
                seams_tsv,
                "\t{:.6}\t{:.6}\t{}",
                row.lat,
                row.lon,
                copy_f64_array(&row.bbox)
            );
        }
        let mut copy_seams = conn
            .copy_in_raw(
                "COPY power_grid_seams_raw (
                     seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
                     osm_type, osm_id, reason, label, lat, lon, bbox
                 ) FROM STDIN WITH (FORMAT text)",
            )
            .await
            .context("starting COPY into power_grid_seams_raw")?;
        copy_seams.send(seams_tsv.as_bytes()).await?;
        copy_seams.finish().await?;

        sqlx::raw_sql(
            "INSERT INTO power_grid_seams_stage (
                 seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
                 osm_type, osm_id, reason, label, geom, bbox
             )
             SELECT
                 r.seed_a,
                 r.seed_b,
                 r.corridor_idx,
                 r.hop_idx,
                 r.element_kind,
                 r.circuit_id,
                 r.osm_type,
                 r.osm_id,
                 r.reason,
                 r.label,
                 COALESCE(
                     poly.geom,
                     pt.geom,
                     ln.geom,
                     ST_Transform(ST_SetSRID(ST_MakePoint(r.lon, r.lat), 4326), 3857)
                 ) AS geom,
                 r.bbox
             FROM power_grid_seams_raw r
             LEFT JOIN power_polygon poly
               ON r.element_kind IN ('bus_coarse', 'bus_fine')
              AND poly.osm_type = r.osm_type
              AND poly.osm_id = r.osm_id
             LEFT JOIN power_point pt
               ON r.element_kind = 'node'
              AND pt.osm_type = 'N'
              AND pt.osm_id = r.osm_id
             LEFT JOIN power_line ln
               ON r.element_kind = 'circuit'
              AND r.osm_type = 'W'
              AND ln.osm_id = r.osm_id;",
        )
        .execute(&mut **conn)
        .await
        .context("materializing power_grid_seams_stage geometries")?;
    }

    // Non-bridging secondary attachment (same proven rules for <40 kV lines, plants,
    // transition substations, point features, and post-solve intra-grid HVDC).
    sqlx::raw_sql(
        "ANALYZE power_solved_circuit_stage;
         ANALYZE power_solved_circuit_member_stage;
         ANALYZE power_grid_membership_stage;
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

    // Post-solve intra-grid HVDC tagging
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

    let hvdc_sql: &'static str = if graph.has_slim_ways {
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

    let hvdc_assignments =
        resolve_intra_grid_hvdc(&hvdc_lines, &graph.dc_blocked_nodes, &graph.crossing_nodes);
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

    // Build `power_circuit_summary_stage` (regular table!) and populate split-part `circuits` JSON
    // directly from `power_solved_circuit_stage` + `power_solved_circuit_member_stage` + `power_circuit`
    // OSM metadata (plus any disused/construction mapped OSM circuits so none disappear).
    sqlx::raw_sql(
        "WITH solved_info AS (
             SELECT
                 sc.circuit_id,
                 sc.max_voltage,
                 pc.name,
                 jsonb_strip_nulls(jsonb_build_object(
                     'id', sc.circuit_id,
                     'k', sc.kind,
                     'syn', NULLIF(sc.is_synthetic, false),
                     'g', sc.grid_id,
                     'mr', sc.mode_reason,
                     'bi', sc.bus_index,
                     'bc', sc.bus_count,
                     'or', sc.open_reason,
                     'anom', NULLIF(sc.anomaly_count, 0),
                     'name', pc.name,
                     'ref', pc.ref,
                     'refs', pc.refs,
                     'v', COALESCE(pc.voltage_pretty, sc.voltage_pretty),
                     'mv', COALESCE(pc.max_voltage, sc.max_voltage),
                     'freq', COALESCE(pc.frequency, sc.frequency),
                     'dc', NULLIF(sc.is_dc, false),
                     'cables', pc.cables,
                     'op', pc.operator,
                     'op_wd', pc.operator_wikidata,
                     'start', pc.start_date,
                     'open', NULLIF(sc.normally_open, false),
                     'const', NULLIF(COALESCE(pc.construction, false), false),
                     'disused', NULLIF(COALESCE(pc.disused, false), false),
                     'km', NULLIF(sc.length_km, 0.0),
                     'subs', CASE
                         WHEN sc.substation_names IS NOT NULL AND cardinality(sc.substation_names) > 0
                         THEN to_jsonb(sc.substation_names)
                     END,
                     'wd', pc.wikidata,
                     'wp', pc.wikipedia,
                     'web', pc.website,
                     'bbox', CASE
                         WHEN sc.bbox IS NOT NULL AND cardinality(sc.bbox) = 4
                         THEN jsonb_build_array(
                             round(sc.bbox[1]::numeric, 5),
                             round(sc.bbox[2]::numeric, 5),
                             round(sc.bbox[3]::numeric, 5),
                             round(sc.bbox[4]::numeric, 5)
                         )
                     END
                 )) AS info
             FROM power_solved_circuit_stage sc
             LEFT JOIN power_circuit pc
               ON NOT sc.is_synthetic AND pc.osm_id = sc.circuit_id
         ),
         inactive_direct AS (
             SELECT
                 c.osm_id AS circuit_id,
                 m->>'type' AS mtype,
                 (m->>'id')::bigint AS mid,
                 COALESCE(m->>'role', '') AS role
             FROM power_circuit c
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
             WHERE (c.disused OR c.construction)
               AND NOT EXISTS (
                   SELECT 1 FROM power_solved_circuit_stage sc WHERE sc.circuit_id = c.osm_id
               )
         ),
         inactive_ways AS (
             SELECT circuit_id, mid AS way_id
             FROM inactive_direct
             WHERE mtype = 'w' AND role NOT IN ('substation', 'sub_station', 'endpoint')
         ),
         inactive_line_agg AS (
             SELECT
                 iw.circuit_id,
                 ST_Extent(l.geom)::geometry AS env,
                 round((sum(ST_Length(ST_Transform(l.geom, 4326)::geography)) / 1000.0)::numeric, 1)::double precision AS length_km
             FROM inactive_ways iw
             JOIN power_line l ON l.osm_id = iw.way_id
             GROUP BY iw.circuit_id
         ),
         inactive_info AS (
             SELECT
                 c.osm_id AS circuit_id,
                 c.max_voltage,
                 c.name,
                 jsonb_strip_nulls(jsonb_build_object(
                     'id', c.osm_id,
                     'k', 'mapped_circuit',
                     'name', c.name,
                     'ref', c.ref,
                     'refs', c.refs,
                     'v', c.voltage_pretty,
                     'mv', c.max_voltage,
                     'freq', c.frequency,
                     'dc', NULLIF(c.is_dc, false),
                     'cables', c.cables,
                     'op', c.operator,
                     'op_wd', c.operator_wikidata,
                     'start', c.start_date,
                     'open', NULLIF(c.normally_open, false),
                     'const', NULLIF(c.construction, false),
                     'disused', NULLIF(c.disused, false),
                     'km', NULLIF(COALESCE(la.length_km, 0.0), 0.0),
                     'wd', c.wikidata,
                     'wp', c.wikipedia,
                     'web', c.website,
                     'bbox', CASE
                         WHEN la.env IS NOT NULL
                         THEN jsonb_build_array(
                             round(ST_XMin(ST_Transform(ST_SetSRID(la.env, 3857), 4326))::numeric, 5),
                             round(ST_YMin(ST_Transform(ST_SetSRID(la.env, 3857), 4326))::numeric, 5),
                             round(ST_XMax(ST_Transform(ST_SetSRID(la.env, 3857), 4326))::numeric, 5),
                             round(ST_YMax(ST_Transform(ST_SetSRID(la.env, 3857), 4326))::numeric, 5)
                         )
                     END
                 )) AS info
             FROM power_circuit c
             JOIN inactive_line_agg la ON la.circuit_id = c.osm_id
         ),
         all_info AS (
             SELECT circuit_id, max_voltage, name, info FROM solved_info
             UNION ALL
             SELECT circuit_id, max_voltage, name, info FROM inactive_info
         ),
         whole_links AS (
             SELECT member_kind, osm_type, osm_id, circuit_id
             FROM power_solved_circuit_member_stage
             WHERE part_idx = -1
             UNION
             SELECT 'L'::char(1), 'W'::char(1), way_id, circuit_id
             FROM inactive_ways
             UNION
             SELECT
                 'S'::char(1),
                 CASE mtype WHEN 'w' THEN 'W'::char(1) ELSE 'R'::char(1) END,
                 mid,
                 circuit_id
             FROM inactive_direct
             WHERE mtype IN ('w', 'r') AND role IN ('substation', 'sub_station', 'endpoint')
         )
         INSERT INTO power_circuit_summary_stage (member_kind, osm_type, osm_id, circuit_ids, circuits)
         SELECT
             wl.member_kind,
             wl.osm_type,
             wl.osm_id,
             ';' || string_agg(ai.circuit_id::text, ';' ORDER BY ai.circuit_id) || ';' AS circuit_ids,
             jsonb_agg(
                 ai.info
                 ORDER BY (ai.circuit_id < 0) ASC, ai.max_voltage DESC NULLS LAST, ai.name NULLS LAST, ai.circuit_id
             )::text AS circuits
         FROM whole_links wl
         JOIN all_info ai ON ai.circuit_id = wl.circuit_id
         GROUP BY wl.member_kind, wl.osm_type, wl.osm_id;

         UPDATE power_grid_line_split_stage sp
         SET circuits = sub.circuits
         FROM (
             SELECT
                 m.osm_id,
                 m.part_idx,
                 jsonb_agg(
                     jsonb_strip_nulls(jsonb_build_object(
                         'id', sc.circuit_id,
                         'k', sc.kind,
                         'syn', NULLIF(sc.is_synthetic, false),
                         'g', sc.grid_id,
                         'mr', sc.mode_reason,
                         'bi', sc.bus_index,
                         'bc', sc.bus_count,
                         'v', sc.voltage_pretty,
                         'mv', sc.max_voltage,
                         'km', NULLIF(sc.length_km, 0.0),
                         'subs', CASE
                             WHEN sc.substation_names IS NOT NULL AND cardinality(sc.substation_names) > 0
                             THEN to_jsonb(sc.substation_names)
                         END,
                         'bbox', CASE
                             WHEN sc.bbox IS NOT NULL AND cardinality(sc.bbox) = 4
                             THEN jsonb_build_array(
                                 round(sc.bbox[1]::numeric, 5),
                                 round(sc.bbox[2]::numeric, 5),
                                 round(sc.bbox[3]::numeric, 5),
                                 round(sc.bbox[4]::numeric, 5)
                             )
                         END
                     ))
                     ORDER BY sc.circuit_id
                 )::text AS circuits
             FROM power_solved_circuit_member_stage m
             JOIN power_solved_circuit_stage sc ON sc.circuit_id = m.circuit_id
             WHERE m.member_kind = 'L' AND m.part_idx >= 0
             GROUP BY m.osm_id, m.part_idx
         ) sub
         WHERE sp.osm_id = sub.osm_id AND sp.part_idx = sub.part_idx;",
    )
    .execute(&mut **conn)
    .await
    .context("building power_circuit_summary_stage and split-part circuit metadata")?;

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

    // Atomic diff-upsert inside a single transaction (zero ACCESS EXCLUSIVE locks).
    sqlx::raw_sql(
        "BEGIN;
         DELETE FROM power_solved_circuit c
         WHERE NOT EXISTS (
             SELECT 1 FROM power_solved_circuit_stage s WHERE s.circuit_id = c.circuit_id
         );
         INSERT INTO power_solved_circuit (
             circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason,
             grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count,
             max_voltage, voltage_pretty, frequency, is_dc, length_km,
             substation_names, bbox, anomaly_count
         )
         SELECT
             circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason,
             grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count,
             max_voltage, voltage_pretty, frequency, is_dc, length_km,
             substation_names, bbox, anomaly_count
         FROM power_solved_circuit_stage
         ON CONFLICT (circuit_id) DO UPDATE
         SET kind                = EXCLUDED.kind,
             is_synthetic        = EXCLUDED.is_synthetic,
             mode_reason         = EXCLUDED.mode_reason,
             normally_open       = EXCLUDED.normally_open,
             open_reason         = EXCLUDED.open_reason,
             grid_id             = EXCLUDED.grid_id,
             substation_osm_type = EXCLUDED.substation_osm_type,
             substation_osm_id   = EXCLUDED.substation_osm_id,
             bus_index           = EXCLUDED.bus_index,
             bus_count           = EXCLUDED.bus_count,
             max_voltage         = EXCLUDED.max_voltage,
             voltage_pretty      = EXCLUDED.voltage_pretty,
             frequency           = EXCLUDED.frequency,
             is_dc               = EXCLUDED.is_dc,
             length_km           = EXCLUDED.length_km,
             substation_names    = EXCLUDED.substation_names,
             bbox                = EXCLUDED.bbox,
             anomaly_count       = EXCLUDED.anomaly_count
         WHERE power_solved_circuit.kind IS DISTINCT FROM EXCLUDED.kind
            OR power_solved_circuit.mode_reason IS DISTINCT FROM EXCLUDED.mode_reason
            OR power_solved_circuit.normally_open IS DISTINCT FROM EXCLUDED.normally_open
            OR power_solved_circuit.open_reason IS DISTINCT FROM EXCLUDED.open_reason
            OR power_solved_circuit.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_solved_circuit.bus_index IS DISTINCT FROM EXCLUDED.bus_index
            OR power_solved_circuit.bus_count IS DISTINCT FROM EXCLUDED.bus_count
            OR power_solved_circuit.max_voltage IS DISTINCT FROM EXCLUDED.max_voltage
            OR power_solved_circuit.length_km IS DISTINCT FROM EXCLUDED.length_km
            OR power_solved_circuit.substation_names IS DISTINCT FROM EXCLUDED.substation_names
            OR power_solved_circuit.bbox IS DISTINCT FROM EXCLUDED.bbox
            OR power_solved_circuit.anomaly_count IS DISTINCT FROM EXCLUDED.anomaly_count;

         DELETE FROM power_solved_circuit_member m
         WHERE NOT EXISTS (
             SELECT 1 FROM power_solved_circuit_member_stage s
             WHERE s.circuit_id = m.circuit_id
               AND s.member_kind = m.member_kind
               AND s.osm_type = m.osm_type
               AND s.osm_id = m.osm_id
               AND s.part_idx = m.part_idx
         );
         INSERT INTO power_solved_circuit_member (circuit_id, member_kind, osm_type, osm_id, part_idx)
         SELECT circuit_id, member_kind, osm_type, osm_id, part_idx
         FROM power_solved_circuit_member_stage
         ON CONFLICT (circuit_id, member_kind, osm_type, osm_id, part_idx) DO NOTHING;

         DELETE FROM power_solved_circuit_edge e
         WHERE NOT EXISTS (
             SELECT 1 FROM power_solved_circuit_edge_stage s
             WHERE s.circuit_a = e.circuit_a
               AND s.circuit_b = e.circuit_b
               AND s.link_kind = e.link_kind
               AND s.via_osm_id = e.via_osm_id
         );
         INSERT INTO power_solved_circuit_edge (
             circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight
         )
         SELECT circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight
         FROM power_solved_circuit_edge_stage
         ON CONFLICT (circuit_a, circuit_b, link_kind, via_osm_id) DO UPDATE
         SET via_osm_type = EXCLUDED.via_osm_type,
             weight       = EXCLUDED.weight
         WHERE power_solved_circuit_edge.via_osm_type IS DISTINCT FROM EXCLUDED.via_osm_type
            OR power_solved_circuit_edge.weight IS DISTINCT FROM EXCLUDED.weight;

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
         INSERT INTO power_grid_line_split (osm_id, part_idx, grid_id, grid_ids, circuit_ids, circuits, geom)
         SELECT osm_id, part_idx, grid_id, grid_ids, circuit_ids, circuits, geom
         FROM power_grid_line_split_stage
         ON CONFLICT (osm_id, part_idx) DO UPDATE
         SET grid_id     = EXCLUDED.grid_id,
             grid_ids    = EXCLUDED.grid_ids,
             circuit_ids = EXCLUDED.circuit_ids,
             circuits    = EXCLUDED.circuits,
             geom        = EXCLUDED.geom
         WHERE power_grid_line_split.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_grid_line_split.grid_ids IS DISTINCT FROM EXCLUDED.grid_ids
            OR power_grid_line_split.circuit_ids IS DISTINCT FROM EXCLUDED.circuit_ids
            OR power_grid_line_split.circuits IS DISTINCT FROM EXCLUDED.circuits
            OR NOT ST_OrderingEquals(power_grid_line_split.geom, EXCLUDED.geom);

         DELETE FROM power_grid_stats st
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_stats_stage s
             WHERE s.grid_id = st.grid_id
         );
         INSERT INTO power_grid_stats (
             grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams, updated_at
         )
         SELECT grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams, now()
         FROM power_grid_stats_stage
         ON CONFLICT (grid_id) DO UPDATE
         SET name            = EXCLUDED.name,
             way_count       = EXCLUDED.way_count,
             approx_km       = EXCLUDED.approx_km,
             max_voltage     = EXCLUDED.max_voltage,
             colliding_seeds = EXCLUDED.colliding_seeds,
             seams           = EXCLUDED.seams,
             updated_at      = now();

         DELETE FROM power_grid_seams sm
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_seams_stage s
             WHERE s.seed_a = sm.seed_a
               AND s.seed_b = sm.seed_b
               AND s.corridor_idx = sm.corridor_idx
               AND s.hop_idx = sm.hop_idx
         );
         INSERT INTO power_grid_seams (
             seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
             osm_type, osm_id, reason, label, geom, bbox
         )
         SELECT
             seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
             osm_type, osm_id, reason, label, geom, bbox
         FROM power_grid_seams_stage
         ON CONFLICT (seed_a, seed_b, corridor_idx, hop_idx) DO UPDATE
         SET element_kind = EXCLUDED.element_kind,
             circuit_id   = EXCLUDED.circuit_id,
             osm_type     = EXCLUDED.osm_type,
             osm_id       = EXCLUDED.osm_id,
             reason       = EXCLUDED.reason,
             label        = EXCLUDED.label,
             geom         = EXCLUDED.geom,
             bbox         = EXCLUDED.bbox;

         DELETE FROM power_circuit_summary cs
         WHERE NOT EXISTS (
             SELECT 1 FROM power_circuit_summary_stage s
             WHERE s.member_kind = cs.member_kind
               AND s.osm_type = cs.osm_type
               AND s.osm_id = cs.osm_id
         );
         INSERT INTO power_circuit_summary (member_kind, osm_type, osm_id, circuit_ids, circuits)
         SELECT member_kind, osm_type, osm_id, circuit_ids, circuits
         FROM power_circuit_summary_stage
         ON CONFLICT (member_kind, osm_type, osm_id) DO UPDATE
         SET circuit_ids = EXCLUDED.circuit_ids,
             circuits    = EXCLUDED.circuits
         WHERE power_circuit_summary.circuit_ids IS DISTINCT FROM EXCLUDED.circuit_ids
            OR power_circuit_summary.circuits IS DISTINCT FROM EXCLUDED.circuits;
         COMMIT;",
    )
    .execute(&mut **conn)
    .await
    .context("swapping solved circuits, grid membership, seams, and stats")?;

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
                              tmp_conv_polys, tmp_dc_subs, tmp_fine_subs,
                              tmp_labeled_line_endpoints,
                              power_solved_circuit_stage,
                              power_solved_circuit_member_stage,
                              power_solved_circuit_edge_stage,
                              power_grid_membership_stage,
                              power_grid_line_split_raw,
                              power_grid_line_split_stage,
                              power_grid_stats_stage,
                              power_grid_seams_raw,
                              power_grid_seams_stage,
                              power_circuit_summary_stage;
         ANALYZE power_solved_circuit;
         ANALYZE power_solved_circuit_member;
         ANALYZE power_solved_circuit_edge;
         ANALYZE power_grid_membership;
         ANALYZE power_grid_line_split;
         ANALYZE power_grid_stats;
         ANALYZE power_grid_seams;
         ANALYZE power_circuit_summary;",
    )
    .execute(&mut **conn)
    .await
    .context("cleaning up temp tables and analyzing grid tables")?;

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let total_circuits = circuit_out.circuits.len();

    let top_summary: Vec<String> = stage2
        .stats
        .iter()
        .take(10)
        .map(|s| format!("{}({}w/{:.0}km)", s.grid_id, s.way_count, s.approx_km))
        .collect();

    info!(
        bulk_lines = graph.lines.len(),
        substations = graph.substations.len(),
        mapped_circuits = graph.mapped_circuits.len(),
        solved_circuits = total_circuits,
        circuit_edges = circuit_out.edges.len(),
        multi_circuit_ways = circuit_out.multi_circuit_ways,
        open_circuit_ways = circuit_out.open_circuit_ways,
        circuit_partitioned_nodes = circuit_out.circuit_partitioned_nodes,
        grids = stage2.stats.len(),
        members = staged_members,
        hvdc_tagged,
        multi_grid_members = staged_multi_grid_members,
        split_ways = staged_split_ways,
        split_parts = staged_split_parts,
        collisions = stage2.seed_collisions,
        persisted_seam_hops = stage2.seams.len(),
        freq_blocked_nodes = circuit_out.freq_blocked_nodes,
        freq_blocked_subs = circuit_out.freq_blocked_subs,
        fetch_ms,
        stage1_ms,
        stage2_ms,
        elapsed_ms,
        top = %top_summary.join(", "),
        "two-stage circuit and synchronous grid solve complete"
    );

    Ok(GridRunSummary {
        grids: stage2.stats.len(),
        members: usize::try_from(staged_members).unwrap_or(0),
        circuits: total_circuits,
        collisions: stage2.seed_collisions,
        elapsed_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::super::circuits::format_voltage_pretty;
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
            make_sub('W', 5001, SubstationMode::Coarse, vec![(1, None), (2, None)]),
            make_sub(
                'W',
                5003,
                SubstationMode::Fine { has_barriers: true },
                vec![(2, None), (3, None)],
            ),
            make_sub('W', 5002, SubstationMode::Coarse, vec![(4, None), (5, None)]),
        ];

        let (s1, s2) = run_two_stage(&lines, &blocked, &HashSet::new(), &subs, &[]);
        assert_eq!(s2.seed_collisions, 0);
        assert_eq!(s1.freq_blocked_subs, 1);

        let by_key: HashMap<_, _> = s2
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), (m.grid_id.as_str(), m.grid_ids.as_deref())))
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
            Some(&("ERCOT", Some(&["ERCOT".to_owned(), "Eastern".to_owned()][..])))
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
            make_line(10, Some(138_000), LineFreq::Hz60, 30.65, -97.70, &[100, 101]),
            make_line(50, Some(138_000), LineFreq::Hz60, 28.72, -100.49, &[101, 102, 900, 201]),
            make_line(20, Some(138_000), LineFreq::Hz60, 19.43, -99.13, &[201, 202]),
            make_line(70, Some(345_000), LineFreq::Hz60, 30.66, -97.69, &[100, 301, 902, 302, 100]),
        ];
        let blocked = HashMap::from([
            (900, BarrierKind::Switch),
            (902, BarrierKind::Switch),
        ]);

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

        // Single-grid closed ring bus (way 70) stays whole in ERCOT
        assert!(
            s2.memberships
                .iter()
                .any(|m| m.osm_type == 'W' && m.osm_id == 70 && m.grid_id == "ERCOT")
        );
    }

    #[test]
    fn multi_circuit_shared_pylon_isolates_grids_and_puts_grid_id_on_each_circuit() {
        let lines = vec![
            make_line(10, Some(345_000), LineFreq::Hz60, 39.95, -82.99, &[100, 300]),
            make_line(11, Some(345_000), LineFreq::Hz60, 41.50, -104.00, &[302, 101]),
            make_line(12, Some(345_000), LineFreq::Hz60, 41.60, -103.80, &[101, 102]),
            make_line(20, Some(230_000), LineFreq::Hz60, 35.95, -114.95, &[200, 300]),
            make_line(21, Some(230_000), LineFreq::Hz60, 42.10, -104.80, &[302, 201]),
            make_line(22, Some(230_000), LineFreq::Hz60, 42.20, -105.00, &[201, 202]),
            make_line(30, Some(345_000), LineFreq::Hz60, 42.11, -104.88, &[300, 390, 301]),
            make_line(31, Some(345_000), LineFreq::Hz60, 42.12, -104.86, &[301, 391, 302]),
            make_line(32, Some(69_000), LineFreq::Hz60, 42.13, -104.87, &[390, 395]),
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
        assert_eq!(s2.circuit_grid_ids.get(&9001).map(String::as_str), Some("Eastern"));
        assert_eq!(s2.circuit_grid_ids.get(&9002).map(String::as_str), Some("WECC"));

        let by_key: HashMap<_, _> = s2
            .memberships
            .iter()
            .map(|m| ((m.osm_type, m.osm_id), (m.grid_id.as_str(), m.grid_ids.as_deref())))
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
            make_line(10, Some(345_000), LineFreq::Hz60, 39.95, -82.99, &[100, 101]),
            make_line(20, Some(230_000), LineFreq::Hz60, 35.95, -114.95, &[200, 201]),
            // Tie way 30 has an interior open switch 999 and belongs to mapped circuit 9405
            make_line(30, Some(230_000), LineFreq::Hz60, 38.00, -100.00, &[101, 999, 201]),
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
            make_line(10, Some(115_000), LineFreq::Hz60, 35.95, -114.95, &[100, 101]),
            make_line(11, Some(115_000), LineFreq::Hz60, 47.70, -122.16, &[110, 111]),
            make_line(40, Some(230_000), LineFreq::Hz60, 39.95, -82.99, &[400, 777, 401]),
            make_line(50, Some(138_000), LineFreq::Hz60, 30.65, -97.70, &[500, 777, 501]),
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
        let main_a = make_line(200, Some(500_000), LineFreq::Hz60, -23.60, -46.60, &[10, 11]);
        let main_b = make_line(201, Some(500_000), LineFreq::Hz60, -24.00, -47.00, &[11, 12]);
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
        // 1) Double-circuit Eastern way 30 terminating at un-circuited portal node 500
        //    connects cleanly to un-circuited bays 40/41/42.
        // 2) Shared pylon way 60 carries active Eastern circuit 9302 AND normally-open
        //    circuit 9303 (way 60 -> way 61 -> ERCOT way 10). Active Eastern stays
        //    continuous while open leg 61 stays neutral and isolated from ERCOT.
        let lines = vec![
            make_line(30, Some(345_000), LineFreq::Hz60, 39.95, -82.99, &[499, 500]),
            make_line(40, Some(345_000), LineFreq::Hz60, 39.96, -82.98, &[500, 501]),
            make_line(41, Some(345_000), LineFreq::Hz60, 39.96, -82.97, &[500, 502]),
            make_line(42, Some(345_000), LineFreq::Hz60, 39.97, -82.97, &[501, 502]),
            make_line(10, Some(345_000), LineFreq::Hz60, 30.65, -97.70, &[100, 101]),
            make_line(60, Some(345_000), LineFreq::Hz60, 39.98, -82.96, &[502, 202]),
            make_line(61, Some(345_000), LineFreq::Hz60, 35.10, -90.10, &[202, 100]),
        ];
        let mapped = vec![
            make_mapped(9101, MappedRelationKind::Circuit, false, Some(345_000), LineFreq::Hz60, &[30]),
            make_mapped(9102, MappedRelationKind::Circuit, false, Some(345_000), LineFreq::Hz60, &[30]),
            make_mapped(9302, MappedRelationKind::Circuit, false, Some(345_000), LineFreq::Hz60, &[60]),
            make_mapped(9303, MappedRelationKind::Circuit, true, Some(345_000), LineFreq::Hz60, &[60, 61]),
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
        assert_eq!(s2.circuit_grid_ids.get(&9302).map(String::as_str), Some("Eastern"));
        assert!(!s2.circuit_grid_ids.contains_key(&9303));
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
}
