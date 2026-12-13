use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use sqlx::{PgPool, Row};

use crate::grids::{
    BulkLine, GRID_SEEDS, GridGraph, GridSeed, GridTopology, build_topology, fetch_grid_graph,
    haversine_km,
};

const INF_CAP: u32 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutElement {
    Way {
        osm_id: i64,
        max_voltage: Option<i32>,
        lat_e4: i32,
        lon_e4: i32,
    },
    Node {
        osm_id: i64,
        incident_ways: Vec<i64>,
    },
    Substation {
        osm_type: char,
        osm_id: i64,
        incident_ways: Vec<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeamCut {
    Disconnected,
    OverlappingSeeds,
    ExceedsMaxCut { lower_bound: usize },
    MinCut(Vec<CutElement>),
}

#[derive(Clone, Copy)]
struct FlowEdge {
    to: u32,
    rev: u32,
    cap: u32,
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
        });
        self.adj[v].push(FlowEdge {
            to: u as u32,
            rev: fwd_idx,
            cap: 0,
        });
    }
}

enum SplitKind {
    Way(usize),
    Node(i64, Vec<i64>),
    Substation(char, i64, Vec<i64>),
}

/// Compute an exact vertex-capacitated multi-source / multi-sink minimum cut
/// separating all compatible lines within `seed_a.radius_km` from all compatible
/// lines within `seed_b.radius_km` inside a colliding connected component.
///
/// Every bulk way (outside the seed circles), shared OSM node, and bridging
/// substation polygon has unit cut capacity, so a single dual-grid substation
/// or single border line has cut cost 1 regardless of how many lines enter it.
pub(crate) fn find_min_cut_seams(
    lines: &[BulkLine],
    topo: &mut GridTopology<'_>,
    root: usize,
    seed_a: &GridSeed,
    seed_b: &GridSeed,
    max_cut: usize,
) -> SeamCut {
    // 1. Collect all ways in the colliding component and assign compact IDs 0..m.
    let mut comp_ways: Vec<usize> = Vec::new();
    let mut global_to_local: HashMap<usize, usize> = HashMap::new();
    for idx in 0..lines.len() {
        if topo.dsu.find(idx) == root {
            let local = comp_ways.len();
            global_to_local.insert(idx, local);
            comp_ways.push(idx);
        }
    }
    let m = comp_ways.len();
    if m == 0 {
        return SeamCut::Disconnected;
    }

    // 2. Identify super-source (seed_a radius) and super-sink (seed_b radius) ways.
    let mut is_source = vec![false; m];
    let mut is_sink = vec![false; m];
    let mut source_count = 0usize;
    let mut sink_count = 0usize;

    for (local, &global_idx) in comp_ways.iter().enumerate() {
        let l = &lines[global_idx];
        if !l.freq.conflicts_with(seed_a.freq)
            && haversine_km(seed_a.lat, seed_a.lon, l.lat, l.lon) <= seed_a.radius_km
        {
            is_source[local] = true;
            source_count += 1;
        }
        if !l.freq.conflicts_with(seed_b.freq)
            && haversine_km(seed_b.lat, seed_b.lon, l.lat, l.lon) <= seed_b.radius_km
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

    // 3. Gather active shared-node and bridging-substation hubs inside this component.
    let mut active_hubs: Vec<(SplitKind, Vec<usize>)> = Vec::new();
    for (nid, incident) in &topo.node_bridges {
        if incident.len() < 2 || topo.dsu.find(incident[0]) != root {
            continue;
        }
        let local_inc: Vec<usize> = incident
            .iter()
            .filter_map(|g| global_to_local.get(g).copied())
            .collect();
        if local_inc.len() >= 2 {
            let way_ids: Vec<i64> = local_inc
                .iter()
                .map(|&l| lines[comp_ways[l]].osm_id)
                .collect();
            active_hubs.push((SplitKind::Node(*nid, way_ids), local_inc));
        }
    }
    for (stype, sid, did_bridge, incident) in &topo.sub_bridges {
        if !did_bridge || incident.len() < 2 || topo.dsu.find(incident[0]) != root {
            continue;
        }
        let local_inc: Vec<usize> = incident
            .iter()
            .filter_map(|g| global_to_local.get(g).copied())
            .collect();
        if local_inc.len() >= 2 {
            let way_ids: Vec<i64> = local_inc
                .iter()
                .map(|&l| lines[comp_ways[l]].osm_id)
                .collect();
            active_hubs.push((SplitKind::Substation(*stype, *sid, way_ids), local_inc));
        }
    }

    // 4. Build split-vertex flow graph:
    //    S = 0, T = 1
    //    way i: (2 + 2*i) -> (2 + 2*i + 1)
    //    hub h: (2 + 2*m + 2*h) -> (2 + 2*m + 2*h + 1)
    let s_node = 0usize;
    let t_node = 1usize;
    let hub_base = 2 + 2 * m;
    let total_nodes = hub_base + 2 * active_hubs.len();
    let mut fg = FlowGraph::new(total_nodes);

    let mut cuttable_splits: Vec<(usize, SplitKind)> = Vec::with_capacity(m + active_hubs.len());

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
            fg.add_edge(u_in, u_out, 1);
            cuttable_splits.push((u_in, SplitKind::Way(comp_ways[i])));
        }
    }

    for (h, (kind, local_inc)) in active_hubs.into_iter().enumerate() {
        let h_in = hub_base + 2 * h;
        let h_out = h_in + 1;
        fg.add_edge(h_in, h_out, 1);
        for w in local_inc {
            let w_in = 2 + 2 * w;
            let w_out = w_in + 1;
            fg.add_edge(w_out, h_in, INF_CAP);
            fg.add_edge(h_out, w_in, INF_CAP);
        }
        cuttable_splits.push((h_in, kind));
    }

    // 5. Edmonds-Karp max-flow with early exit once flow exceeds max_cut.
    //    Because every finite edge has capacity 1, this runs at most max_cut + 1
    //    non-recursive BFS passes (zero stack-overflow risk on planet graphs).
    let mut visited_epoch = vec![0u32; total_nodes];
    let mut parent_node = vec![0u32; total_nodes];
    let mut parent_edge = vec![0u32; total_nodes];
    let mut queue = VecDeque::with_capacity(4096);
    let mut epoch: u32 = 0;
    let mut flow = 0usize;

    loop {
        epoch = epoch.wrapping_add(1);
        if epoch == 0 {
            visited_epoch.fill(0);
            epoch = 1;
        }
        queue.clear();
        visited_epoch[s_node] = epoch;
        queue.push_back(s_node);

        let mut found = false;
        while let Some(u) = queue.pop_front() {
            if u == t_node {
                found = true;
                break;
            }
            for (ei, e) in fg.adj[u].iter().enumerate() {
                let v = e.to as usize;
                if e.cap > 0 && visited_epoch[v] != epoch {
                    visited_epoch[v] = epoch;
                    parent_node[v] = u as u32;
                    parent_edge[v] = ei as u32;
                    queue.push_back(v);
                }
            }
        }

        if !found {
            break;
        }

        let mut bottleneck = u32::MAX;
        let mut v = t_node;
        while v != s_node {
            let u = parent_node[v] as usize;
            let ei = parent_edge[v] as usize;
            bottleneck = bottleneck.min(fg.adj[u][ei].cap);
            v = u;
        }

        if bottleneck >= INF_CAP {
            return SeamCut::OverlappingSeeds;
        }

        let mut v = t_node;
        while v != s_node {
            let u = parent_node[v] as usize;
            let ei = parent_edge[v] as usize;
            let rev = fg.adj[u][ei].rev as usize;
            fg.adj[u][ei].cap -= bottleneck;
            fg.adj[v][rev].cap += bottleneck;
            v = u;
        }

        flow += bottleneck as usize;
        if flow > max_cut {
            return SeamCut::ExceedsMaxCut { lower_bound: flow };
        }
    }

    if flow == 0 {
        return SeamCut::Disconnected;
    }

    // 6. The final unsuccessful BFS left visited_epoch[u] == epoch as the exact S-side
    //    reachable set in the residual graph. Every split vertex crossing from R to
    //    V \ R is in the exact minimum vertex cut.
    let mut cut = Vec::with_capacity(flow);
    for (u_in, kind) in cuttable_splits {
        let u_out = u_in + 1;
        if visited_epoch[u_in] == epoch && visited_epoch[u_out] != epoch {
            let elem = match kind {
                SplitKind::Way(global_idx) => {
                    let l = &lines[global_idx];
                    CutElement::Way {
                        osm_id: l.osm_id,
                        max_voltage: l.max_voltage,
                        lat_e4: (l.lat * 10_000.0).round() as i32,
                        lon_e4: (l.lon * 10_000.0).round() as i32,
                    }
                }
                SplitKind::Node(osm_id, incident_ways) => CutElement::Node {
                    osm_id,
                    incident_ways,
                },
                SplitKind::Substation(osm_type, osm_id, incident_ways) => CutElement::Substation {
                    osm_type,
                    osm_id,
                    incident_ways,
                },
            };
            cut.push(elem);
        }
    }

    SeamCut::MinCut(cut)
}

#[derive(Debug, Default)]
struct WayMeta {
    name: Option<String>,
    operator: Option<String>,
    max_voltage: Option<i32>,
    line_subtype: Option<String>,
    lat: Option<f64>,
    lon: Option<f64>,
}

#[derive(Debug, Default)]
struct SubMeta {
    name: Option<String>,
    operator: Option<String>,
    substation: Option<String>,
    lat: Option<f64>,
    lon: Option<f64>,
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

/// Diagnose synchronous grid seed collisions by running exact multi-source
/// vertex min-cuts against the live PostGIS graph and printing the exact
/// bottleneck ways, shared nodes, and bridging substations with OSM URLs.
pub async fn trace_grid_seams(
    pool: &PgPool,
    seed_a_filter: Option<&str>,
    seed_b_filter: Option<&str>,
    max_cut: usize,
) -> Result<()> {
    let start = Instant::now();
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for seam tracing")?;

    let GridGraph {
        lines,
        blocked_nodes,
        substations,
    } = fetch_grid_graph(&mut conn).await?;
    let fetch_ms = start.elapsed().as_millis();

    let mut topo = build_topology(&lines, &blocked_nodes, &substations, GRID_SEEDS);

    // Map grid_id -> (root, &GridSeed)
    let mut seed_by_id: HashMap<&str, (usize, &GridSeed)> = HashMap::new();
    for (&root, list) in &topo.root_seeds {
        for &(seed, _) in list {
            seed_by_id.insert(seed.grid_id, (root, seed));
        }
    }

    // Decide which colliding seed pairs to analyze.
    let mut pairs: Vec<(usize, &GridSeed, &GridSeed, f64)> = Vec::new();
    match (seed_a_filter, seed_b_filter) {
        (Some(a_id), Some(b_id)) => {
            let Some(&(root_a, seed_a)) = seed_by_id.get(a_id) else {
                bail!("seed '{a_id}' did not match any component in database");
            };
            let Some(&(root_b, seed_b)) = seed_by_id.get(b_id) else {
                bail!("seed '{b_id}' did not match any component in database");
            };
            if root_a != root_b {
                println!(
                    "Seeds {} and {} are already isolated (different components).",
                    seed_a.grid_id, seed_b.grid_id
                );
                return Ok(());
            }
            let dist = haversine_km(seed_a.lat, seed_a.lon, seed_b.lat, seed_b.lon);
            pairs.push((root_a, seed_a, seed_b, dist));
        }
        (Some(only), None) | (None, Some(only)) => {
            let Some(&(root, seed)) = seed_by_id.get(only) else {
                bail!("seed '{only}' did not match any component in database");
            };
            if let Some(list) = topo.root_seeds.get(&root) {
                for &(other, _) in list {
                    if other.grid_id != seed.grid_id {
                        let dist = haversine_km(seed.lat, seed.lon, other.lat, other.lon);
                        pairs.push((root, seed, other, dist));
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
                        pairs.push((root, a, b, dist));
                    }
                }
            }
        }
    }

    pairs.sort_by(|x, y| x.3.total_cmp(&y.3));

    println!(
        "Loaded {} bulk lines and {} safe substations in {} ms.",
        lines.len(),
        substations.len(),
        fetch_ms
    );

    if pairs.is_empty() {
        println!("No colliding curated seed pairs found.");
        return Ok(());
    }

    let mut results: Vec<(&GridSeed, &GridSeed, f64, SeamCut)> = Vec::with_capacity(pairs.len());
    let mut way_ids_needed: HashSet<i64> = HashSet::new();
    let mut sub_keys_needed: HashSet<(char, i64)> = HashSet::new();

    for (root, seed_a, seed_b, dist_km) in pairs {
        let cut = find_min_cut_seams(&lines, &mut topo, root, seed_a, seed_b, max_cut);
        if let SeamCut::MinCut(ref elems) = cut {
            for elem in elems {
                match elem {
                    CutElement::Way { osm_id, .. } => {
                        way_ids_needed.insert(*osm_id);
                    }
                    CutElement::Node { incident_ways, .. } => {
                        for &w in incident_ways {
                            way_ids_needed.insert(w);
                        }
                    }
                    CutElement::Substation {
                        osm_type,
                        osm_id,
                        incident_ways,
                    } => {
                        sub_keys_needed.insert((*osm_type, *osm_id));
                        for &w in incident_ways {
                            way_ids_needed.insert(w);
                        }
                    }
                }
            }
        }
        results.push((seed_a, seed_b, dist_km, cut));
    }

    // Fetch metadata for only the cut elements (~tens of rows).
    let mut way_meta: HashMap<i64, WayMeta> = HashMap::new();
    if !way_ids_needed.is_empty() {
        let ids: Vec<i64> = way_ids_needed.into_iter().collect();
        let rows = sqlx::query(
            "SELECT
                 osm_id,
                 name,
                 operator,
                 max_voltage,
                 line_subtype,
                 ST_Y(ST_Transform(ST_PointOnSurface(geom), 4326)) AS lat,
                 ST_X(ST_Transform(ST_PointOnSurface(geom), 4326)) AS lon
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
                    line_subtype: r.get("line_subtype"),
                    lat: r.get("lat"),
                    lon: r.get("lon"),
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
                 poly.substation,
                 pt.name,
                 pt.operator,
                 ST_Y(ST_Transform(ST_PointOnSurface(poly.geom), 4326)) AS lat,
                 ST_X(ST_Transform(ST_PointOnSurface(poly.geom), 4326)) AS lon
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
                            substation: r.get("substation"),
                            lat: r.get("lat"),
                            lon: r.get("lon"),
                        },
                    );
                }
            }
        }
    }

    sqlx::raw_sql("DROP TABLE IF EXISTS tmp_barrier_pts, tmp_conv_polys, tmp_dc_subs;")
        .execute(&mut *conn)
        .await
        .ok();

    for (seed_a, seed_b, dist_km, cut) in results {
        println!(
            "\n=== {} <-> {} ({:.0} km apart) ===",
            seed_a.grid_id, seed_b.grid_id, dist_km
        );
        match cut {
            SeamCut::Disconnected => println!("  (disconnected)"),
            SeamCut::OverlappingSeeds => println!("  (seed circles overlap)"),
            SeamCut::ExceedsMaxCut { lower_bound } => {
                println!(
                    "  min-cut > {max_cut} (at least {lower_bound} disjoint paths; broadly meshed)"
                );
            }
            SeamCut::MinCut(elems) => {
                println!("  exact min-cut = {}", elems.len());
                for (i, elem) in elems.iter().enumerate() {
                    match elem {
                        CutElement::Way {
                            osm_id,
                            max_voltage,
                            lat_e4,
                            lon_e4,
                        } => {
                            let m = way_meta.get(osm_id);
                            let lat = m
                                .and_then(|x| x.lat)
                                .unwrap_or(f64::from(*lat_e4) / 10_000.0);
                            let lon = m
                                .and_then(|x| x.lon)
                                .unwrap_or(f64::from(*lon_e4) / 10_000.0);
                            let kv = fmt_kv(m.and_then(|x| x.max_voltage).or(*max_voltage));
                            let sub = m.and_then(|x| x.line_subtype.as_deref()).unwrap_or("line");
                            let name = m.and_then(|x| x.name.as_deref()).unwrap_or("-");
                            let op = m.and_then(|x| x.operator.as_deref()).unwrap_or("-");
                            println!(
                                "  [{}] WAY  way/{}  {} ({})  ({:.4},{:.4})  name={:?}  op={:?}  https://www.openstreetmap.org/way/{}",
                                i + 1,
                                osm_id,
                                kv,
                                sub,
                                lat,
                                lon,
                                name,
                                op,
                                osm_id
                            );
                        }
                        CutElement::Node {
                            osm_id,
                            incident_ways,
                        } => {
                            let first_meta = incident_ways.first().and_then(|w| way_meta.get(w));
                            let coords = first_meta
                                .and_then(|m| Some((m.lat?, m.lon?)))
                                .map(|(la, lo)| format!("~({la:.4},{lo:.4})"))
                                .unwrap_or_else(|| "(?)".to_owned());
                            let ops: Vec<&str> = incident_ways
                                .iter()
                                .filter_map(|w| way_meta.get(w)?.operator.as_deref())
                                .collect();
                            println!(
                                "  [{}] NODE node/{}  {}  ways={:?}  ops={:?}  https://www.openstreetmap.org/node/{}",
                                i + 1,
                                osm_id,
                                coords,
                                incident_ways,
                                ops,
                                osm_id
                            );
                        }
                        CutElement::Substation {
                            osm_type,
                            osm_id,
                            incident_ways,
                        } => {
                            let m = sub_meta.get(&(*osm_type, *osm_id));
                            let coords = m
                                .and_then(|x| Some((x.lat?, x.lon?)))
                                .map(|(la, lo)| format!("({la:.4},{lo:.4})"))
                                .unwrap_or_else(|| "(?)".to_owned());
                            let sub_kind = m
                                .and_then(|x| x.substation.as_deref())
                                .unwrap_or("substation");
                            let name = m.and_then(|x| x.name.as_deref()).unwrap_or("-");
                            let op = m.and_then(|x| x.operator.as_deref()).unwrap_or("-");
                            let path = osm_type_path(*osm_type);
                            println!(
                                "  [{}] SUB  {}{}  {}  sub={}  name={:?}  op={:?}  ways={:?}  https://www.openstreetmap.org/{}/{}",
                                i + 1,
                                osm_type,
                                osm_id,
                                coords,
                                sub_kind,
                                name,
                                op,
                                incident_ways,
                                path,
                                osm_id
                            );
                        }
                    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grids::{LineFreq, SubstationBridge};

    fn make_line(osm_id: i64, lat: f64, lon: f64, nodes: &[i64]) -> BulkLine {
        BulkLine {
            osm_id,
            max_voltage: Some(345_000),
            freq: LineFreq::Hz60,
            length_km: 20.0,
            lat,
            lon,
            nodes: nodes.to_vec(),
        }
    }

    #[test]
    fn finds_exact_vertex_min_cut_across_border_way_and_dual_substation() {
        // Two dense metro clusters around ERCOT (30.65, -97.70) and Eastern (39.95, -82.99)
        // linked ONLY by two narrow border seams:
        //   1. border way 9001 (connecting node 102 in ERCOT to node 202 in Eastern)
        //   2. dual-grid substation W70001 (bridging ERCOT way 103 to Eastern way 203)
        let lines = vec![
            // ERCOT cluster (3 ways inside ERCOT seed radius)
            make_line(101, 30.65, -97.70, &[100, 101]),
            make_line(102, 30.66, -97.69, &[101, 102]),
            make_line(103, 30.67, -97.68, &[100, 103]),
            // Mid-path way outside both seed circles (border seam #1)
            make_line(9001, 35.00, -90.00, &[102, 202]),
            // Eastern cluster (3 ways inside Eastern seed radius)
            make_line(201, 39.95, -82.99, &[200, 201]),
            make_line(202, 39.96, -82.98, &[201, 202]),
            make_line(203, 39.97, -82.97, &[200, 203]),
        ];

        let subs = vec![SubstationBridge {
            osm_type: 'W',
            osm_id: 70_001,
            bridge_lines: true,
            way_ids: vec![103, 203],
        }];

        let mut topo = build_topology(&lines, &HashSet::new(), &subs, GRID_SEEDS);
        let root = topo.dsu.find(0);
        let ercot = GRID_SEEDS.iter().find(|s| s.grid_id == "ERCOT").unwrap();
        let eastern = GRID_SEEDS.iter().find(|s| s.grid_id == "Eastern").unwrap();

        let cut = find_min_cut_seams(&lines, &mut topo, root, ercot, eastern, 10);
        match cut {
            SeamCut::MinCut(elems) => {
                assert_eq!(
                    elems.len(),
                    2,
                    "expected exact min-cut of size 2: {elems:?}"
                );
                assert!(
                    elems.iter().any(|e| matches!(
                        e,
                        CutElement::Substation {
                            osm_type: 'W',
                            osm_id: 70_001,
                            ..
                        }
                    )),
                    "expected dual substation W70001 in cut: {elems:?}"
                );
                assert!(
                    elems.iter().any(|e| matches!(
                        e,
                        CutElement::Way { osm_id: 9001, .. }
                            | CutElement::Node {
                                osm_id: 102 | 202,
                                ..
                            }
                    )),
                    "expected border way 9001 (or its endpoint node) in cut: {elems:?}"
                );
            }
            other => panic!("expected MinCut, got {other:?}"),
        }
    }
}
