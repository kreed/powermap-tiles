use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use osmpbf::{Element, ElementReader, RelMemberType};
use tracing::info;

use super::dedup::{CandidateVer, Geom, MAX_VT_TS, VisualFeature, build_intervals};
use super::pg_copy::{CopyWriters, EmitCounts, LINES_TSV_NAME, POINTS_TSV_NAME, POLYGONS_TSV_NAME};
use super::power::{ParsedPower, PowerKind, parse_power_tags};
use super::store::{CoordHistoryStore, CoordVer, WayRingHistoryStore};

/// Window for coalescing rapid node-move bursts (e.g. modified nodes uploaded
/// seconds after a modified way in the same OSM changeset).
const CHANGESET_BURST_SECS: u32 = 3_600;

#[derive(Debug, Clone, Copy)]
pub struct ExtractOpts {
    pub start_ts: u32,
    pub min_duration_secs: u32,
}

impl Default for ExtractOpts {
    fn default() -> Self {
        Self {
            start_ts: super::dedup::DEFAULT_START_TS,
            min_duration_secs: 604_800,
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct ExtractStats {
    pub nodes_seen: u64,
    pub ways_seen: u64,
    pub rels_seen: u64,
    pub emitted: EmitCounts,
}

struct RawNodeVer {
    ts: u32,
    visible: bool,
    lat_e7: i32,
    lon_e7: i32,
    power: Option<ParsedPower>,
}

struct RawWayVer {
    ts: u32,
    visible: bool,
    refs: Vec<i64>,
    power: Option<ParsedPower>,
}

struct RawRelVer {
    ts: u32,
    visible: bool,
    rel_type: Option<String>,
    members: Vec<(RelMemberType, i64)>,
    power: Option<ParsedPower>,
}

fn millis_to_u32(ms: Option<i64>) -> u32 {
    ms.map(|v| (v / 1000).clamp(0, i64::from(u32::MAX)) as u32)
        .unwrap_or(0)
}

fn resolve_way_coords(refs: &[i64], ts: u32, nodes: &CoordHistoryStore) -> Vec<(i32, i32)> {
    let mut coords = Vec::with_capacity(refs.len());
    for &nid in refs {
        if let Some(c) = nodes.get_at(nid, ts) {
            coords.push(c);
        }
    }
    coords
}

/// Given a way's own timestamp `base_ts` and sorted node-move timestamps strictly
/// inside `(base_ts, next_ts)`, return `(emit_ts, lookup_ts)` pairs representing
/// the way's initial state (settled past any same-changeset node-move burst) plus
/// any later minor-version geometry updates.
fn coalesce_eval_times(base_ts: u32, raw_changes: &mut [u32]) -> Vec<(u32, u32)> {
    if raw_changes.is_empty() {
        return vec![(base_ts, base_ts)];
    }
    raw_changes.sort_unstable();

    let mut bursts: Vec<u32> = Vec::new();
    let mut burst_end = raw_changes[0];
    for &t in &raw_changes[1..] {
        if t.saturating_sub(burst_end) <= CHANGESET_BURST_SECS {
            burst_end = t;
        } else {
            bursts.push(burst_end);
            burst_end = t;
        }
    }
    bursts.push(burst_end);

    let mut evals = Vec::with_capacity(bursts.len() + 1);
    let mut idx = 0;
    if bursts[0].saturating_sub(base_ts) <= CHANGESET_BURST_SECS {
        evals.push((base_ts, bursts[0]));
        idx = 1;
    } else {
        evals.push((base_ts, base_ts));
    }
    for &t in &bursts[idx..] {
        evals.push((t, t));
    }
    evals
}

fn bbox_midpoint(pts: &[(i32, i32)]) -> Option<(i32, i32)> {
    if pts.is_empty() {
        return None;
    }
    let mut min_lat = i32::MAX;
    let mut max_lat = i32::MIN;
    let mut min_lon = i32::MAX;
    let mut max_lon = i32::MIN;
    for &(lat, lon) in pts {
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
    }
    Some((
        ((i64::from(min_lat) + i64::from(max_lat)) / 2) as i32,
        ((i64::from(min_lon) + i64::from(max_lon)) / 2) as i32,
    ))
}

fn mean_point(pts: &[(i32, i32)]) -> Option<(i32, i32)> {
    if pts.is_empty() {
        return None;
    }
    let mut sum_lat: i64 = 0;
    let mut sum_lon: i64 = 0;
    for &(lat, lon) in pts {
        sum_lat += i64::from(lat);
        sum_lon += i64::from(lon);
    }
    let n = pts.len() as i64;
    Some(((sum_lat / n) as i32, (sum_lon / n) as i32))
}

/// Fast Pass 0 over the filtered `.osh.pbf`: collect all way IDs referenced by any
/// `type=multipolygon` power relation so Pass 1 only retains full ring geometries for those ways.
fn collect_multipolygon_member_ways(input: &Path) -> Result<HashSet<i64>> {
    let t0 = Instant::now();
    let reader =
        ElementReader::from_path(input).with_context(|| format!("opening {}", input.display()))?;
    let mut member_ways: HashSet<i64> = HashSet::new();
    let mut mp_rels = 0u64;

    reader.for_each(|element| {
        let Element::Relation(r) = element else {
            return;
        };
        if !r.info().visible() {
            return;
        }
        let mut is_mp = false;
        for (k, v) in r.tags() {
            if k == "type" && v == "multipolygon" {
                is_mp = true;
                break;
            }
        }
        if !is_mp {
            return;
        }
        let Some(p) = parse_power_tags(r.tags()) else {
            return;
        };
        if !p.include_in_history_polygons() {
            return;
        }
        mp_rels += 1;
        for m in r.members() {
            if m.member_type == RelMemberType::Way {
                member_ways.insert(m.member_id);
            }
        }
    })?;

    info!(
        mp_rel_versions = mp_rels,
        member_ways = member_ways.len(),
        elapsed_s = t0.elapsed().as_secs(),
        "Pre-scanned multipolygon relation member ways"
    );
    Ok(member_ways)
}

struct Extractor<WL: Write, WP: Write, WG: Write> {
    out: CopyWriters<WL, WP, WG>,
    opts: ExtractOpts,
    t0: Instant,
    mp_member_ways: HashSet<i64>,
    node_store: CoordHistoryStore,
    way_store: CoordHistoryStore,
    way_ring_store: WayRingHistoryStore,
    nodes_finalized: bool,
    ways_finalized: bool,
    cur_node_id: Option<i64>,
    cur_node_vers: Vec<RawNodeVer>,
    cur_way_id: Option<i64>,
    cur_way_vers: Vec<RawWayVer>,
    cur_rel_id: Option<i64>,
    cur_rel_vers: Vec<RawRelVer>,
    stats: ExtractStats,
}

impl<WL: Write, WP: Write, WG: Write> Extractor<WL, WP, WG> {
    fn new(out: CopyWriters<WL, WP, WG>, opts: ExtractOpts, mp_member_ways: HashSet<i64>) -> Self {
        Self {
            out,
            opts,
            t0: Instant::now(),
            mp_member_ways,
            node_store: CoordHistoryStore::default(),
            way_store: CoordHistoryStore::default(),
            way_ring_store: WayRingHistoryStore::default(),
            nodes_finalized: false,
            ways_finalized: false,
            cur_node_id: None,
            cur_node_vers: Vec::new(),
            cur_way_id: None,
            cur_way_vers: Vec::new(),
            cur_rel_id: None,
            cur_rel_vers: Vec::new(),
            stats: ExtractStats::default(),
        }
    }

    fn push_node(&mut self, id: i64, ver: RawNodeVer) -> Result<()> {
        self.stats.nodes_seen += 1;
        if self.cur_node_id != Some(id) {
            if let Some(prev_id) = self.cur_node_id {
                self.flush_node_group(prev_id)?;
            }
            self.cur_node_id = Some(id);
        }
        self.cur_node_vers.push(ver);
        Ok(())
    }

    fn flush_node_group(&mut self, id: i64) -> Result<()> {
        if self.cur_node_vers.is_empty() {
            return Ok(());
        }
        self.cur_node_vers.sort_unstable_by_key(|v| v.ts);

        let mut coords: Vec<CoordVer> = self
            .cur_node_vers
            .iter()
            .filter(|v| v.visible)
            .map(|v| CoordVer {
                ts: v.ts,
                lat_e7: v.lat_e7,
                lon_e7: v.lon_e7,
            })
            .collect();
        self.node_store.push_group(id, &mut coords);

        if self.cur_node_vers.iter().any(|v| v.power.is_some()) {
            let candidates: Vec<CandidateVer> = self
                .cur_node_vers
                .iter()
                .map(|v| {
                    let feature = if v.visible {
                        v.power.as_ref().and_then(|p| {
                            p.include_in_history_node_points().then(|| VisualFeature {
                                power: p.clone(),
                                geom: Geom::Point(v.lat_e7, v.lon_e7),
                            })
                        })
                    } else {
                        None
                    };
                    CandidateVer { ts: v.ts, feature }
                })
                .collect();

            for iv in build_intervals(&candidates, self.opts.start_ts, self.opts.min_duration_secs)
            {
                self.out
                    .write_interval('N', id, &iv, &mut self.stats.emitted)?;
            }
        }

        self.cur_node_vers.clear();
        Ok(())
    }

    fn finalize_nodes(&mut self) -> Result<()> {
        if self.nodes_finalized {
            return Ok(());
        }
        if let Some(prev_id) = self.cur_node_id.take() {
            self.flush_node_group(prev_id)?;
        }
        self.node_store.finalize();
        self.nodes_finalized = true;
        info!(
            nodes = self.stats.nodes_seen,
            unique_nodes = self.node_store.len_ids(),
            coord_vers = self.node_store.len_vers(),
            points_emitted_from_nodes = self.stats.emitted.points,
            elapsed_s = self.t0.elapsed().as_secs(),
            "Indexed node coordinate history"
        );
        Ok(())
    }

    fn push_way(&mut self, id: i64, ver: RawWayVer) -> Result<()> {
        self.finalize_nodes()?;
        self.stats.ways_seen += 1;
        if self.cur_way_id != Some(id) {
            if let Some(prev_id) = self.cur_way_id {
                self.flush_way_group(prev_id)?;
            }
            self.cur_way_id = Some(id);
        }
        self.cur_way_vers.push(ver);
        Ok(())
    }

    fn flush_way_group(&mut self, id: i64) -> Result<()> {
        if self.cur_way_vers.is_empty() {
            return Ok(());
        }
        self.cur_way_vers.sort_unstable_by_key(|v| v.ts);

        let has_power = self.cur_way_vers.iter().any(|v| v.power.is_some());
        let is_mp_member = self.mp_member_ways.contains(&id);

        let mut midpoints: Vec<CoordVer> = Vec::with_capacity(self.cur_way_vers.len());
        let mut ring_vers: Vec<(u32, Vec<(i32, i32)>)> = if is_mp_member {
            Vec::with_capacity(self.cur_way_vers.len())
        } else {
            Vec::new()
        };
        let mut candidates: Vec<CandidateVer> = if has_power {
            Vec::with_capacity(self.cur_way_vers.len())
        } else {
            Vec::new()
        };

        let mut change_ts: Vec<u32> = Vec::new();
        for (i, v) in self.cur_way_vers.iter().enumerate() {
            if !v.visible {
                if has_power {
                    candidates.push(CandidateVer {
                        ts: v.ts,
                        feature: None,
                    });
                }
                continue;
            }
            let next_ts = self
                .cur_way_vers
                .get(i + 1)
                .map_or(MAX_VT_TS, |next| next.ts);
            change_ts.clear();
            for &nid in &v.refs {
                self.node_store
                    .collect_change_times_in(nid, v.ts, next_ts, &mut change_ts);
            }
            let eval_times = coalesce_eval_times(v.ts, &mut change_ts);

            for (emit_ts, lookup_ts) in eval_times {
                let pts = resolve_way_coords(&v.refs, lookup_ts, &self.node_store);
                if let Some((lat, lon)) = bbox_midpoint(&pts) {
                    midpoints.push(CoordVer {
                        ts: emit_ts,
                        lat_e7: lat,
                        lon_e7: lon,
                    });
                }
                if is_mp_member && pts.len() >= 2 {
                    ring_vers.push((emit_ts, pts.clone()));
                }
                if !has_power {
                    continue;
                }
                let feature = v.power.as_ref().and_then(|p| {
                    if p.kind.is_line() || p.kind == PowerKind::Portal {
                        if pts.len() < 2 {
                            return None;
                        }
                        Some(VisualFeature {
                            power: p.clone(),
                            geom: Geom::LineString(pts),
                        })
                    } else if p.kind.is_area_kind()
                        || matches!(p.kind, PowerKind::Converter | PowerKind::Compensator)
                    {
                        let is_closed = v.refs.len() >= 4 && v.refs.first() == v.refs.last();
                        if !is_closed || pts.len() < 4 {
                            return None;
                        }
                        let emit_point = p.include_in_history_points();
                        let emit_polygon = p.include_in_history_polygons();
                        if !emit_point && !emit_polygon {
                            return None;
                        }
                        // Initial centroid; refined to ST_PointOnSurface in 02_postload.sql.
                        let ring_no_dup = &pts[..pts.len().saturating_sub(1)];
                        let label = mean_point(ring_no_dup)?;
                        Some(VisualFeature {
                            power: p.clone(),
                            geom: Geom::AreaWay {
                                label,
                                ring: pts,
                                emit_point,
                                emit_polygon,
                            },
                        })
                    } else {
                        None
                    }
                });
                candidates.push(CandidateVer {
                    ts: emit_ts,
                    feature,
                });
            }
        }

        self.way_store.push_group(id, &mut midpoints);
        if is_mp_member {
            self.way_ring_store.insert_group(id, ring_vers);
        }

        if has_power {
            for iv in build_intervals(&candidates, self.opts.start_ts, self.opts.min_duration_secs)
            {
                self.out
                    .write_interval('W', id, &iv, &mut self.stats.emitted)?;
            }
        }

        self.cur_way_vers.clear();
        Ok(())
    }

    fn finalize_ways(&mut self) -> Result<()> {
        self.finalize_nodes()?;
        if self.ways_finalized {
            return Ok(());
        }
        if let Some(prev_id) = self.cur_way_id.take() {
            self.flush_way_group(prev_id)?;
        }
        self.way_store.finalize();
        self.ways_finalized = true;
        info!(
            ways = self.stats.ways_seen,
            unique_ways = self.way_store.len_ids(),
            mp_member_ways_stored = self.way_ring_store.len(),
            lines_emitted = self.stats.emitted.lines,
            points_emitted = self.stats.emitted.points,
            polygons_emitted = self.stats.emitted.polygons,
            elapsed_s = self.t0.elapsed().as_secs(),
            "Processed ways"
        );
        Ok(())
    }

    fn push_rel(&mut self, id: i64, ver: RawRelVer) -> Result<()> {
        self.finalize_ways()?;
        self.stats.rels_seen += 1;
        if self.cur_rel_id != Some(id) {
            if let Some(prev_id) = self.cur_rel_id {
                self.flush_rel_group(prev_id)?;
            }
            self.cur_rel_id = Some(id);
        }
        self.cur_rel_vers.push(ver);
        Ok(())
    }

    fn flush_rel_group(&mut self, id: i64) -> Result<()> {
        if self.cur_rel_vers.is_empty() {
            return Ok(());
        }
        if !self.cur_rel_vers.iter().any(|v| v.power.is_some()) {
            self.cur_rel_vers.clear();
            return Ok(());
        }
        self.cur_rel_vers.sort_unstable_by_key(|v| v.ts);

        let mut candidates = Vec::with_capacity(self.cur_rel_vers.len());
        for v in &self.cur_rel_vers {
            let feature = if v.visible {
                v.power.as_ref().and_then(|p| {
                    let rel_type = v.rel_type.as_deref()?;
                    match rel_type {
                        "multipolygon"
                            if p.kind.is_area_kind()
                                || matches!(
                                    p.kind,
                                    PowerKind::Converter | PowerKind::Compensator
                                ) =>
                        {
                            let emit_point = p.include_in_history_points();
                            let emit_polygon = p.include_in_history_polygons();
                            if !emit_point && !emit_polygon {
                                return None;
                            }
                            let mut member_pts = Vec::new();
                            let mut rings = Vec::new();
                            for (mtype, mid) in &v.members {
                                match mtype {
                                    RelMemberType::Way => {
                                        if let Some(c) = self.way_store.get_at(*mid, v.ts) {
                                            member_pts.push(c);
                                        }
                                        if emit_polygon
                                            && let Some(pts) =
                                                self.way_ring_store.get_at(*mid, v.ts)
                                        {
                                            rings.push(pts.to_vec());
                                        }
                                    }
                                    RelMemberType::Node => {
                                        if let Some(c) = self.node_store.get_at(*mid, v.ts) {
                                            member_pts.push(c);
                                        }
                                    }
                                    RelMemberType::Relation => {}
                                }
                            }
                            let label = mean_point(&member_pts)?;
                            Some(VisualFeature {
                                power: p.clone(),
                                geom: Geom::AreaRelation {
                                    label,
                                    rings,
                                    emit_point,
                                    emit_polygon,
                                },
                            })
                        }
                        "site" if matches!(p.kind, PowerKind::Plant | PowerKind::Substation) => {
                            let mut member_pts = Vec::new();
                            for (mtype, mid) in &v.members {
                                let pt = match mtype {
                                    RelMemberType::Way => self.way_store.get_at(*mid, v.ts),
                                    RelMemberType::Node => self.node_store.get_at(*mid, v.ts),
                                    RelMemberType::Relation => None,
                                };
                                if let Some(c) = pt {
                                    member_pts.push(c);
                                }
                            }
                            let (lat, lon) = mean_point(&member_pts)?;
                            Some(VisualFeature {
                                power: p.clone(),
                                geom: Geom::Point(lat, lon),
                            })
                        }
                        _ => None,
                    }
                })
            } else {
                None
            };
            candidates.push(CandidateVer { ts: v.ts, feature });
        }

        for iv in build_intervals(&candidates, self.opts.start_ts, self.opts.min_duration_secs) {
            self.out
                .write_interval('R', id, &iv, &mut self.stats.emitted)?;
        }

        self.cur_rel_vers.clear();
        Ok(())
    }

    fn handle_element(&mut self, element: Element<'_>) -> Result<()> {
        match element {
            Element::DenseNode(n) => {
                let (ts, visible) = match n.info() {
                    Some(i) => (millis_to_u32(Some(i.milli_timestamp())), i.visible()),
                    None => (0, true),
                };
                let power = visible.then(|| parse_power_tags(n.tags())).flatten();
                self.push_node(
                    n.id(),
                    RawNodeVer {
                        ts,
                        visible,
                        lat_e7: n.decimicro_lat(),
                        lon_e7: n.decimicro_lon(),
                        power,
                    },
                )
            }
            Element::Node(n) => {
                let info = n.info();
                let ts = millis_to_u32(info.milli_timestamp());
                let visible = info.visible();
                let power = visible.then(|| parse_power_tags(n.tags())).flatten();
                self.push_node(
                    n.id(),
                    RawNodeVer {
                        ts,
                        visible,
                        lat_e7: n.decimicro_lat(),
                        lon_e7: n.decimicro_lon(),
                        power,
                    },
                )
            }
            Element::Way(w) => {
                let info = w.info();
                let ts = millis_to_u32(info.milli_timestamp());
                let visible = info.visible();
                let power = visible.then(|| parse_power_tags(w.tags())).flatten();
                let refs = if visible {
                    w.refs().collect()
                } else {
                    Vec::new()
                };
                self.push_way(
                    w.id(),
                    RawWayVer {
                        ts,
                        visible,
                        refs,
                        power,
                    },
                )
            }
            Element::Relation(r) => {
                let info = r.info();
                let ts = millis_to_u32(info.milli_timestamp());
                let visible = info.visible();
                let mut rel_type: Option<String> = None;
                let power = if visible {
                    for (k, v) in r.tags() {
                        if k == "type" {
                            rel_type = Some(v.to_owned());
                        }
                    }
                    parse_power_tags(r.tags())
                } else {
                    None
                };
                let members = if visible && power.is_some() {
                    r.members().map(|m| (m.member_type, m.member_id)).collect()
                } else {
                    Vec::new()
                };
                self.push_rel(
                    r.id(),
                    RawRelVer {
                        ts,
                        visible,
                        rel_type,
                        members,
                        power,
                    },
                )
            }
        }
    }

    fn finish(mut self) -> Result<ExtractStats> {
        self.finalize_ways()?;
        if let Some(prev_id) = self.cur_rel_id.take() {
            self.flush_rel_group(prev_id)?;
        }
        self.out.flush()?;
        info!(
            nodes = self.stats.nodes_seen,
            ways = self.stats.ways_seen,
            rels = self.stats.rels_seen,
            lines_emitted = self.stats.emitted.lines,
            points_emitted = self.stats.emitted.points,
            polygons_emitted = self.stats.emitted.polygons,
            elapsed_s = self.t0.elapsed().as_secs(),
            "Completed PostGIS COPY TSV extraction"
        );
        Ok(self.stats)
    }
}

/// Extract temporally deduplicated interval rows from an `.osh.pbf` file into
/// `power_line_history.tsv`, `power_point_history.tsv`, and `power_polygon_history.tsv`.
pub fn run_extract(input: &Path, out_dir: &Path, opts: ExtractOpts) -> Result<ExtractStats> {
    let mp_member_ways = collect_multipolygon_member_ways(input)?;

    let reader =
        ElementReader::from_path(input).with_context(|| format!("opening {}", input.display()))?;

    fs::create_dir_all(out_dir).with_context(|| format!("creating {}", out_dir.display()))?;
    let lines_file = File::create(out_dir.join(LINES_TSV_NAME))
        .with_context(|| format!("creating {}", out_dir.join(LINES_TSV_NAME).display()))?;
    let points_file = File::create(out_dir.join(POINTS_TSV_NAME))
        .with_context(|| format!("creating {}", out_dir.join(POINTS_TSV_NAME).display()))?;
    let polygons_file = File::create(out_dir.join(POLYGONS_TSV_NAME))
        .with_context(|| format!("creating {}", out_dir.join(POLYGONS_TSV_NAME).display()))?;

    let writers = CopyWriters {
        lines: BufWriter::with_capacity(1024 * 1024, lines_file),
        points: BufWriter::with_capacity(1024 * 1024, points_file),
        polygons: BufWriter::with_capacity(1024 * 1024, polygons_file),
    };

    let mut extractor = Extractor::new(writers, opts, mp_member_ways);
    let mut loop_err: Option<anyhow::Error> = None;

    reader.for_each(|element| {
        if loop_err.is_some() {
            return;
        }
        if let Err(e) = extractor.handle_element(element) {
            loop_err = Some(e);
        }
    })?;

    if let Some(e) = loop_err {
        return Err(e);
    }

    extractor.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_same_changeset_node_moves_and_emits_minor_versions() {
        let base = 1_465_759_281;
        let later = base + 86_400 * 730;
        let mut changes = vec![later + 10, base + 22, later, base + 50];
        let evals = coalesce_eval_times(base, &mut changes);
        assert_eq!(evals, vec![(base, base + 50), (later + 10, later + 10)]);
    }

    #[test]
    fn emits_base_and_later_minor_version_when_no_initial_burst() {
        let base = 1_400_000_000;
        let later = base + 86_400 * 30;
        let mut changes = vec![later];
        let evals = coalesce_eval_times(base, &mut changes);
        assert_eq!(evals, vec![(base, base), (later, later)]);
    }
}
