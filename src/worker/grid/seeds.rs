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
pub(crate) const MIN_UNNAMED_KM: f64 = 10.0;

/// Maximum weighted min-cut corridors persisted per colliding seed pair.
pub(crate) const MAX_PERSISTED_SEAM_CORRIDORS: usize = 25;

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
}
