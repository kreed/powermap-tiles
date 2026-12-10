//! Compact CSR coordinate-history store for resolving way and relation geometries at any timestamp.
//!
//! Each coordinate version takes 12 bytes (`u32` Unix seconds + `i32` lat_e7 + `i32` lon_e7).
//! Entries must be inserted in ascending `id` order (as guaranteed by `.osh.pbf` files); within
//! an `id`, versions are sorted by timestamp on lookup/insert.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct CoordVer {
    pub ts: u32,
    pub lat_e7: i32,
    pub lon_e7: i32,
}

#[derive(Default)]
pub struct CoordHistoryStore {
    ids: Vec<i64>,
    offsets: Vec<u32>,
    vers: Vec<CoordVer>,
}

impl CoordHistoryStore {
    pub fn push_group(&mut self, id: i64, group: &mut [CoordVer]) {
        if group.is_empty() {
            return;
        }
        debug_assert!(
            self.ids.last().is_none_or(|&prev| prev < id),
            "IDs must be strictly increasing (got {id} after {:?})",
            self.ids.last()
        );
        group.sort_unstable_by_key(|v| v.ts);

        // Deduplicate consecutive versions with identical coordinates to save RAM.
        let start = u32::try_from(self.vers.len()).expect("version count exceeds u32::MAX");
        let mut last_coord: Option<(i32, i32)> = None;
        for &v in group.iter() {
            if last_coord == Some((v.lat_e7, v.lon_e7)) {
                continue;
            }
            self.vers.push(v);
            last_coord = Some((v.lat_e7, v.lon_e7));
        }
        self.ids.push(id);
        self.offsets.push(start);
    }

    pub fn finalize(&mut self) {
        self.offsets
            .push(u32::try_from(self.vers.len()).expect("version count exceeds u32::MAX"));
        self.ids.shrink_to_fit();
        self.offsets.shrink_to_fit();
        self.vers.shrink_to_fit();
    }

    pub fn len_ids(&self) -> usize {
        self.ids.len()
    }

    pub fn len_vers(&self) -> usize {
        self.vers.len()
    }

    /// Look up the coordinate active at timestamp `ts` (latest version with `ver.ts <= ts`,
    /// falling back to the earliest version if `ts` precedes the first recorded version).
    pub fn get_at(&self, id: i64, ts: u32) -> Option<(i32, i32)> {
        let idx = self.ids.binary_search(&id).ok()?;
        let start = self.offsets[idx] as usize;
        let end = self.offsets[idx + 1] as usize;
        let slice = &self.vers[start..end];
        if slice.is_empty() {
            return None;
        }
        // partition_point returns first index where v.ts > ts
        let pos = slice.partition_point(|v| v.ts <= ts);
        let chosen = if pos > 0 { slice[pos - 1] } else { slice[0] };
        Some((chosen.lat_e7, chosen.lon_e7))
    }

    /// Append all coordinate-change timestamps for `id` strictly inside `(after_ts, before_ts)`.
    pub fn collect_change_times_in(
        &self,
        id: i64,
        after_ts: u32,
        before_ts: u32,
        out: &mut Vec<u32>,
    ) {
        let Ok(idx) = self.ids.binary_search(&id) else {
            return;
        };
        let start = self.offsets[idx] as usize;
        let end = self.offsets[idx + 1] as usize;
        let slice = &self.vers[start..end];
        let first = slice.partition_point(|v| v.ts <= after_ts);
        for cv in &slice[first..] {
            if cv.ts >= before_ts {
                break;
            }
            out.push(cv.ts);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_version_at_timestamp_and_dedups_coords() {
        let mut store = CoordHistoryStore::default();
        store.push_group(
            10,
            &mut [
                CoordVer {
                    ts: 100,
                    lat_e7: 300_000_000,
                    lon_e7: -980_000_000,
                },
                CoordVer {
                    ts: 200,
                    lat_e7: 300_000_000,
                    lon_e7: -980_000_000,
                },
                CoordVer {
                    ts: 300,
                    lat_e7: 301_000_000,
                    lon_e7: -981_000_000,
                },
            ],
        );
        store.finalize();

        assert_eq!(store.len_ids(), 1);
        assert_eq!(store.len_vers(), 2);
        assert_eq!(store.get_at(10, 50), Some((300_000_000, -980_000_000)));
        assert_eq!(store.get_at(10, 150), Some((300_000_000, -980_000_000)));
        assert_eq!(store.get_at(10, 300), Some((301_000_000, -981_000_000)));
        assert_eq!(store.get_at(10, 999), Some((301_000_000, -981_000_000)));
        assert_eq!(store.get_at(99, 300), None);
    }
}
