//! Temporal interval construction (`[vf, vt)`) and visual deduplication.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::power::{ParsedPower, PowerKind};

/// Default history archive start: 2012-01-01T00:00:00Z.
pub const DEFAULT_START_TS: u32 = 1_325_376_000;
/// Open-ended upper bound for currently live features: 2100-01-01T00:00:00Z.
pub const MAX_VT_TS: u32 = 4_102_444_800;

/// Quantization grid for visual geometry deduplication (~111 m at the equator, sub-pixel at z10).
/// Coordinates are in `1e-7` degrees, so dividing by `10_000` rounds to `1e-3` degrees.
const QUANTIZE_E7: i32 = 10_000;
/// Douglas-Peucker simplification tolerance (~150 m in `1e-7` degrees) applied only to the
/// visual signature polyline so adding intermediate tower nodes along an unchanged corridor
/// does not split historical intervals.
const SIG_DP_TOL_SQ: f64 = 15_000.0 * 15_000.0;
/// Quantize emitted timestamps to UTC day boundaries so same-day edits share identical
/// `(vf, vt)` values and coalesce cleanly in Tippecanoe.
const DAY_SECS: u32 = 86_400;

fn sq_perp_dist(p: (i32, i32), a: (i32, i32), b: (i32, i32)) -> f64 {
    let dx = f64::from(b.0 - a.0);
    let dy = f64::from(b.1 - a.1);
    let len_sq = dx * dx + dy * dy;
    if len_sq == 0.0 {
        let px = f64::from(p.0 - a.0);
        let py = f64::from(p.1 - a.1);
        return px * px + py * py;
    }
    let t = ((f64::from(p.0 - a.0) * dx + f64::from(p.1 - a.1) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = f64::from(a.0) + t * dx;
    let proj_y = f64::from(a.1) + t * dy;
    let ex = f64::from(p.0) - proj_x;
    let ey = f64::from(p.1) - proj_y;
    ex * ex + ey * ey
}

fn simplify_dp(pts: &[(i32, i32)], tol_sq: f64) -> Vec<(i32, i32)> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;
    let mut stack = vec![(0usize, pts.len() - 1)];
    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let mut max_dist = -1.0f64;
        let mut max_idx = start;
        for (i, &p) in pts.iter().enumerate().take(end).skip(start + 1) {
            let d = sq_perp_dist(p, pts[start], pts[end]);
            if d > max_dist {
                max_dist = d;
                max_idx = i;
            }
        }
        if max_dist > tol_sq {
            keep[max_idx] = true;
            stack.push((start, max_idx));
            stack.push((max_idx, end));
        }
    }
    pts.iter()
        .zip(keep)
        .filter_map(|(&p, k)| k.then_some(p))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Geom {
    Point(i32, i32),             // (lat_e7, lon_e7)
    LineString(Vec<(i32, i32)>), // [(lat_e7, lon_e7), ...]
}

impl Geom {
    fn visual_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        match self {
            Self::Point(lat, lon) => {
                0u8.hash(&mut h);
                (lat / QUANTIZE_E7).hash(&mut h);
                (lon / QUANTIZE_E7).hash(&mut h);
            }
            Self::LineString(pts) => {
                1u8.hash(&mut h);
                let simplified = simplify_dp(pts, SIG_DP_TOL_SQ);
                let mut prev: Option<(i32, i32)> = None;
                for (lat, lon) in simplified {
                    let q = (lat / QUANTIZE_E7, lon / QUANTIZE_E7);
                    if prev != Some(q) {
                        q.hash(&mut h);
                        prev = Some(q);
                    }
                }
            }
        }
        h.finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VisualSig {
    layer: &'static str,
    minzoom: u8,
    kind: PowerKind,
    max_voltage: Option<i32>,
    is_dc: bool,
    construction: bool,
    disused: bool,
    fuel: Option<String>,
    geom_hash: u64,
}

#[derive(Debug, Clone)]
pub struct CandidateVer {
    pub ts: u32,
    pub feature: Option<VisualFeature>,
}

#[derive(Debug, Clone)]
pub struct VisualFeature {
    pub layer: &'static str,
    pub minzoom: u8,
    pub power: ParsedPower,
    pub geom: Geom,
}

impl VisualFeature {
    fn sig(&self) -> VisualSig {
        VisualSig {
            layer: self.layer,
            minzoom: self.minzoom,
            kind: self.power.kind,
            max_voltage: self.power.max_voltage,
            is_dc: self.power.is_dc,
            construction: self.power.construction,
            disused: self.power.disused,
            // Fuel only affects visual icons on plants/generators
            fuel: if matches!(self.power.kind, PowerKind::Plant | PowerKind::Generator) {
                self.power.fuel.clone()
            } else {
                None
            },
            geom_hash: self.geom.visual_hash(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmittedInterval {
    pub vf: u32,
    pub vt: u32,
    pub feature: VisualFeature,
}

/// Convert a sorted list of an OSM object's historical versions into visually deduplicated
/// `[vf, vt)` intervals clamped to `[start_ts, MAX_VT_TS]`.
pub fn build_intervals(
    versions: &[CandidateVer],
    start_ts: u32,
    min_duration_secs: u32,
) -> Vec<EmittedInterval> {
    if versions.is_empty() {
        return Vec::new();
    }

    let mut merged: Vec<(u32, u32, VisualSig, VisualFeature)> = Vec::new();

    for (i, ver) in versions.iter().enumerate() {
        let vf = ver.ts;
        let vt = versions.get(i + 1).map_or(MAX_VT_TS, |next| next.ts);
        if vt <= vf {
            continue;
        }
        let Some(feat) = &ver.feature else {
            continue;
        };
        let sig = feat.sig();
        if let Some(last) = merged.last_mut()
            && last.1 == vf
            && last.2 == sig
        {
            // Visually identical consecutive version: extend the interval and keep the latest geom.
            last.1 = vt;
            last.3 = feat.clone();
        } else {
            merged.push((vf, vt, sig, feat.clone()));
        }
    }

    let mut out = Vec::with_capacity(merged.len());
    for (vf, vt, _, feature) in merged {
        if vt <= start_ts {
            continue;
        }
        let clamped_vf = vf.max(start_ts);
        // Drop short-lived vandal/revert blips, but always keep currently live features (vt == MAX_VT_TS).
        if vt != MAX_VT_TS && vt.saturating_sub(clamped_vf) < min_duration_secs {
            continue;
        }
        let q_vf = (clamped_vf / DAY_SECS) * DAY_SECS;
        let q_vt = if vt == MAX_VT_TS {
            MAX_VT_TS
        } else {
            (vt / DAY_SECS) * DAY_SECS
        };
        if q_vt <= q_vf {
            continue;
        }
        out.push(EmittedInterval {
            vf: q_vf,
            vt: q_vt,
            feature,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power::parse_power_tags;

    fn line_feat(tags: &[(&str, &str)], pts: &[(i32, i32)]) -> VisualFeature {
        let power = parse_power_tags(tags.iter().copied()).unwrap();
        VisualFeature {
            layer: "power-line",
            minzoom: power.line_minzoom().unwrap(),
            power,
            geom: Geom::LineString(pts.to_vec()),
        }
    }

    #[test]
    fn merges_non_visual_edits_splits_voltage_upgrades_and_closes_on_delete() {
        let pts_a = [(300_000_000, -980_000_000), (301_000_000, -981_000_000)];
        // Adding an intermediate tower node along the same corridor + ~20m nudge quantizes identically
        let pts_nudge = [
            (300_000_200, -980_000_100),
            (300_500_050, -980_500_050),
            (301_000_000, -981_000_000),
        ];

        let versions = vec![
            // Mapped in 2011 (before 2012 start) as bare power=line
            CandidateVer {
                ts: 1_300_000_000,
                feature: Some(line_feat(&[("power", "line")], &pts_a)),
            },
            // Non-visual edit (operator + intermediate tower + 20m nudge) in 2014 -> should merge
            CandidateVer {
                ts: 1_400_000_000,
                feature: Some(line_feat(
                    &[("power", "line"), ("operator", "ERCOT")],
                    &pts_nudge,
                )),
            },
            // Voltage tagged as 345 kV in 2016 -> new interval (minzoom 0)
            CandidateVer {
                ts: 1_460_000_000,
                feature: Some(line_feat(
                    &[("power", "line"), ("voltage", "345000")],
                    &pts_nudge,
                )),
            },
            // Deleted in 2020 -> closes second interval
            CandidateVer {
                ts: 1_580_000_000,
                feature: None,
            },
        ];

        let intervals = build_intervals(&versions, DEFAULT_START_TS, 86_400);
        assert_eq!(intervals.len(), 2);
        assert_eq!(intervals[0].vf, DEFAULT_START_TS);
        assert_eq!(intervals[0].vt, (1_460_000_000 / DAY_SECS) * DAY_SECS);
        assert_eq!(intervals[0].feature.power.max_voltage, None);
        assert_eq!(intervals[0].feature.minzoom, 5);

        assert_eq!(intervals[1].vf, (1_460_000_000 / DAY_SECS) * DAY_SECS);
        assert_eq!(intervals[1].vt, (1_580_000_000 / DAY_SECS) * DAY_SECS);
        assert_eq!(intervals[1].feature.power.max_voltage, Some(345_000));
        assert_eq!(intervals[1].feature.minzoom, 0);
    }

    #[test]
    fn drops_transient_blips_but_keeps_live_features() {
        let pts = [(300_000_000, -980_000_000), (301_000_000, -981_000_000)];
        let versions = vec![
            CandidateVer {
                ts: 1_500_000_000,
                feature: Some(line_feat(&[("power", "line")], &pts)),
            },
            // Deleted 10 minutes later -> blip dropped
            CandidateVer {
                ts: 1_500_000_600,
                feature: None,
            },
            // Re-added and still live -> kept
            CandidateVer {
                ts: 1_700_000_000,
                feature: Some(line_feat(&[("power", "line")], &pts)),
            },
        ];

        let intervals = build_intervals(&versions, DEFAULT_START_TS, 86_400);
        assert_eq!(intervals.len(), 1);
        assert_eq!(intervals[0].vf, (1_700_000_000 / DAY_SECS) * DAY_SECS);
        assert_eq!(intervals[0].vt, MAX_VT_TS);
    }
}
