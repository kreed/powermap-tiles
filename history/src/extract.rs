use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use osmpbf::{Element, ElementReader, RelMemberType};
use tracing::info;

use crate::dedup::{CandidateVer, Geom, MAX_VT_TS, VisualFeature, build_intervals};
use crate::geojson::{EmitCounts, write_interval};
use crate::power::{ParsedPower, PowerKind, parse_power_tags};
use crate::store::{CoordHistoryStore, CoordVer};

/// Window for coalescing rapid node-move bursts (e.g. modified nodes uploaded
/// seconds after a modified way in the same OSM changeset).
const CHANGESET_BURST_SECS: u32 = 3_600;

#[derive(Debug, Clone, Copy)]
pub struct ExtractOpts {
    pub start_ts: u32,
    pub min_duration_secs: u32,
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

    // Group changes separated by <= CHANGESET_BURST_SECS into bursts, taking each
    // burst's final timestamp so all nodes uploaded in the same changeset settle.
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
        // Same changeset/session: emit at base_ts using settled post-burst node coords.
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

struct Extractor<W: Write> {
    out: W,
    opts: ExtractOpts,
    t0: Instant,
    node_store: CoordHistoryStore,
    way_store: CoordHistoryStore,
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

impl<W: Write> Extractor<W> {
    fn new(out: W, opts: ExtractOpts) -> Self {
        Self {
            out,
            opts,
            t0: Instant::now(),
            node_store: CoordHistoryStore::default(),
            way_store: CoordHistoryStore::default(),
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
                            let minzoom = p.point_minzoom()?;
                            Some(VisualFeature {
                                layer: "power-point",
                                minzoom,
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
                write_interval(&mut self.out, &iv, &mut self.stats.emitted)?;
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
        let mut midpoints: Vec<CoordVer> = Vec::with_capacity(self.cur_way_vers.len());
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
                if !has_power {
                    continue;
                }
                let feature = v.power.as_ref().and_then(|p| {
                    if p.kind.is_line() {
                        if pts.len() < 2 {
                            return None;
                        }
                        let minzoom = p.line_minzoom()?;
                        Some(VisualFeature {
                            layer: "power-line",
                            minzoom,
                            power: p.clone(),
                            geom: Geom::LineString(pts),
                        })
                    } else if p.kind.is_area_point() {
                        let is_closed = v.refs.len() >= 4 && v.refs.first() == v.refs.last();
                        if !is_closed || pts.len() < 3 {
                            return None;
                        }
                        let minzoom = p.point_minzoom()?;
                        // Exclude duplicate closing vertex when averaging centroid.
                        let ring = &pts[..pts.len().saturating_sub(1)];
                        let (lat, lon) = mean_point(ring)?;
                        Some(VisualFeature {
                            layer: "power-point",
                            minzoom,
                            power: p.clone(),
                            geom: Geom::Point(lat, lon),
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

        if has_power {
            for iv in build_intervals(&candidates, self.opts.start_ts, self.opts.min_duration_secs)
            {
                write_interval(&mut self.out, &iv, &mut self.stats.emitted)?;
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
            lines_emitted = self.stats.emitted.lines,
            points_emitted = self.stats.emitted.points,
            elapsed_s = self.t0.elapsed().as_secs(),
            "Processed ways"
        );
        Ok(())
    }

    fn push_rel(&mut self, id: i64, ver: RawRelVer) -> Result<()> {
        self.finalize_ways()?;
        self.stats.rels_seen += 1;
        if self.cur_rel_id != Some(id) {
            if self.cur_rel_id.is_some() {
                self.flush_rel_group()?;
            }
            self.cur_rel_id = Some(id);
        }
        self.cur_rel_vers.push(ver);
        Ok(())
    }

    fn flush_rel_group(&mut self) -> Result<()> {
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
                    let supported = match rel_type {
                        "multipolygon" => p.kind.is_area_point(),
                        "site" => matches!(p.kind, PowerKind::Plant | PowerKind::Substation),
                        _ => false,
                    };
                    if !supported {
                        return None;
                    }
                    let minzoom = p.point_minzoom()?;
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
                        layer: "power-point",
                        minzoom,
                        power: p.clone(),
                        geom: Geom::Point(lat, lon),
                    })
                })
            } else {
                None
            };
            candidates.push(CandidateVer { ts: v.ts, feature });
        }

        for iv in build_intervals(&candidates, self.opts.start_ts, self.opts.min_duration_secs) {
            write_interval(&mut self.out, &iv, &mut self.stats.emitted)?;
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
        if self.cur_rel_id.is_some() {
            self.flush_rel_group()?;
        }
        self.out.flush()?;
        info!(
            nodes = self.stats.nodes_seen,
            ways = self.stats.ways_seen,
            rels = self.stats.rels_seen,
            lines_emitted = self.stats.emitted.lines,
            points_emitted = self.stats.emitted.points,
            elapsed_s = self.t0.elapsed().as_secs(),
            "Completed GeoJSONSeq extraction"
        );
        Ok(self.stats)
    }
}

/// Extract temporally deduplicated GeoJSONSeq features from an `.osh.pbf` file into `output`
/// (or stdout if `output` is `None` or `"-"`).
pub fn run_extract(input: &Path, output: Option<&Path>, opts: ExtractOpts) -> Result<ExtractStats> {
    let reader =
        ElementReader::from_path(input).with_context(|| format!("opening {}", input.display()))?;

    let writer: BufWriter<Box<dyn Write>> = match output {
        Some(p) if p.as_os_str() != "-" => {
            if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            let f = File::create(p).with_context(|| format!("creating {}", p.display()))?;
            BufWriter::with_capacity(1024 * 1024, Box::new(f))
        }
        _ => BufWriter::with_capacity(1024 * 1024, Box::new(io::stdout().lock())),
    };

    let mut extractor = Extractor::new(writer, opts);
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
        let base = 1_465_759_281; // 2016-06-12T19:21:21Z
        // Node moved 22s later in same changeset, plus another node moved 50s later,
        // plus a later minor-version realignment 2 years later in two edits 10s apart.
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
